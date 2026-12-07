// wgpu auto-trait checks exceed the default compiler recursion depth.
#![recursion_limit = "256"]

use crate::gui::{Button, ButtonVariant};

use num_traits::ToPrimitive;

use anyhow::Result;
use commands::{AnnotationSettings, ManagerSettings, PalleteCommand};
use gpui::{
    Action, Animation, AnimationExt, App, AppContext, AssetSource, AsyncWindowContext, Bounds,
    Context, Div, Entity, ExternalPaths, FocusHandle, Focusable, ImageSource, KeyBinding,
    KeyDownEvent, KeyUpEvent, Menu, MenuItem, ModifiersChangedEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ObjectFit, Pixels, Point, RenderImage, Rgba, ScrollWheelEvent,
    SharedString, Stateful, TitlebarOptions, WeakEntity, Window, WindowBounds, WindowOptions, div,
    img, prelude::*, px, size,
};
use gui::annotations::{
    AnnotationPanel, AnnotationPanelEvent, get_add_count_type_command, get_commit_path_command,
    get_convert_to_manual_command, get_count_navigation_command, get_delete_last_draft_command,
    get_delete_reviewed_count_command, get_select_count_type_command,
    get_toggle_layer_visibility_command, send_annotation_command,
};
use gui::busy::{BusyOverlay, set_pipeline_busy};
use gui::code_editor::{
    EditorCopy, EditorCut, EditorPaste, EditorRedo, EditorSelectAll, EditorUndo,
    KEY_CONTEXT as CODE_EDITOR_CONTEXT,
};
use gui::feedback::{FeedbackModal, render_toast_stack};
use gui::generic_picker::PickerPaste;
use gui::hyperstack_bar::{HyperstackBar, ViewSelected};
use gui::hyperstack_importer::{HyperstackImporter, ImporterClosed};
use gui::icon::Icon;
use gui::palette::{CommandPalette, PaletteDismissed};
use gui::prompts::{
    ImportChoice, ask_export_scope, ask_image_arrangement, confirm_discard_annotations,
    confirm_input_change,
};
use gui::sidebar::{ToolSelected, ToolSidebar};
use gui::theme;
use gui::tool_panel::{self, ListDirection};
use gui::workspace::{
    CANVAS_TOOLBAR_WIDTH, SIDEBAR_GRIP_WIDTH, SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH, SidebarTab,
    TOOLBAR_HEIGHT, WorkspaceLayout,
};
use image::{Frame, RgbaImage};
use rfd::FileDialog;
use rust_embed::RustEmbed;
use shortcuts::{
    AddCountType, CommitPath, ConvertLayerToManual, DeleteCountTool, DeleteLastDraftSegment,
    DeleteLayer, DeleteReviewedCount, LassoCountTool, LoadAnnotations, NewCountLayer,
    NewTraceLayer, NextChannel, NextCount, OpenAddToolMenu, OpenFile, OpenPipeline, PlaceCountTool,
    PreviousChannel, PreviousCount, Quit, RemoveSelectedTool, RenameLayer, SaveAnnotations,
    SaveImage, SavePipeline, SelectCountTypeAt, SelectNextLayer, SelectNextTool,
    SelectPreviousLayer, SelectPreviousTool, SelectToolAt, SmartTraceTool, ToggleCommandPalette,
    ToggleCompositeChannel, ToggleLayerVisibility, ToggleSelectedToolEnabled, ToggleSidebar,
    ToggleToolInputChannel, ZoomFit, ZoomIn, ZoomOut, get_shortcut_keys,
};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;
use std::{mem, panic, ptr};
use strawberry_backend::{Pipeline, hyperstack::collect_file_names};
use strawberry_types::{
    AnnotationCommand, AnnotationLayerKind, AnnotationSnapshot, CanvasTarget, Coordinates,
    Dimension, ExportScope, FeedbackLevel, FrontendMessage, ImageArrangement,
    InputChangeConfirmation, ManualAnnotationTool, OutputFrame, PipelineCommand, PipelineProgress,
    PlaneProgress, Shape,
    overlay::{CircleStyle, OverlayCollection, OverlayElement},
};
use tokio::{
    runtime::Runtime,
    sync::{broadcast, oneshot},
};

#[derive(RustEmbed)]
#[folder = "../../assets/icons"]
#[prefix = "icons/"]
struct Assets;

mod commands;
mod gui;
mod shortcuts;
mod tools;

const MOVEMENT_SPEED: f32 = 800.0;

const ACTIVITY_SHOW_DELAY: Duration = Duration::from_millis(300);
const ACTIVITY_LINGER: Duration = Duration::from_millis(250);

/// Busy-indicator state for one pipeline run.
struct PipelineActivity {
    label: String,
    stage: usize,
    total: usize,
    planes: Option<PlaneProgress>,
    /// Flips once the run outlasts `ACTIVITY_SHOW_DELAY`.
    shown: bool,
    /// The run ended but the indicator is lingering; a new run's progress
    /// message clears this and takes the indicator over seamlessly.
    finishing: bool,
}

impl PipelineActivity {
    /// Format the active stage and any completed plane counts for the canvas.
    fn format_status(&self) -> String {
        let label = if self.total > 1 {
            format!(
                "{} · {}/{}",
                self.label,
                self.stage.saturating_add(1),
                self.total
            )
        } else {
            self.label.clone()
        };
        match self.planes {
            Some(planes) => format!("{label} · {}/{} planes", planes.completed, planes.total),
            None if self.total > 1 => label,
            None => format!("{label}…"),
        }
    }

    /// Fill the existing progress bar by completed planes when counts are available.
    fn render_progress_fill(&self) -> impl IntoElement {
        let fill = div().h_full().bg(gui::theme::ACCENT);
        if let Some(planes) = self.planes {
            let completed = planes.completed.to_f32().unwrap_or_default();
            let total = planes.total.to_f32().unwrap_or(1.0).max(1.0);
            fill.w(gpui::relative(completed / total)).into_any_element()
        } else {
            fill.w_full()
                .with_animation(
                    "pipeline-busy-pulse",
                    Animation::new(Duration::from_millis(1500))
                        .repeat()
                        .with_easing(gpui::pulsating_between(0.3, 1.0)),
                    gpui::Styled::opacity,
                )
                .into_any_element()
        }
    }
}

impl AssetSource for Assets {
    /// Load an embedded application asset by its path.
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(Self::get(path).map(|file| file.data))
    }

    /// List embedded application assets whose paths start with `path`.
    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        Ok(Self::iter()
            .filter(|asset| asset.starts_with(path))
            .map(SharedString::from)
            .collect())
    }
}

/// The plane and pointer position captured when a canvas gesture began.
struct CanvasGesture {
    target: CanvasTarget,
    origin: Point<Pixels>,
    dragged: bool,
}

struct PrimaryViewer {
    focus_handle: FocusHandle,
    zoom_level: f32,
    original_width: u32,
    original_height: u32,
    pan_x: f32,
    pan_y: f32,
    pressed_keys: HashSet<String>,
    command_receiver: tokio::sync::broadcast::Receiver<FrontendMessage>,
    command_sender: strawberry_types::CommandSender,
    output_frame_receiver: tokio::sync::watch::Receiver<Option<strawberry_types::OutputFrame>>,
    display_image: ImageSource,
    displayed_frame: Weak<RgbaImage>,
    output_is_current: bool,
    img_coords: Arc<RwLock<Option<Bounds<Pixels>>>>,
    overlays: OverlayCollection,
    annotations: Arc<AnnotationSnapshot>,
    segmentation_labeling: bool,
    canvas_target: Option<CanvasTarget>,
    canvas_gesture: Option<CanvasGesture>,
    annotation_images: HashMap<usize, (Arc<RgbaImage>, Arc<RenderImage>)>,
    snap_target: Option<(f32, f32)>,
    toasts: Vec<Entity<FeedbackModal>>,
    lost_channels_toast: Option<Entity<FeedbackModal>>,
    last_viewport_size: Option<gpui::Size<Pixels>>,
    pan_loop_running: bool,
    activity: Option<PipelineActivity>,
    activity_epoch: u64,
    busy_overlay: Entity<BusyOverlay>,
    palette: Option<Entity<CommandPalette>>,
    focus_before_palette: Option<FocusHandle>,
    commands: Rc<[PalleteCommand]>,
    sidebar: Entity<ToolSidebar>,
    annotation_panel: Entity<AnnotationPanel>,
    importer: Option<Entity<HyperstackImporter>>,
    hyperstack_bar: Entity<HyperstackBar>,
    /// Shape of the displayed output, which sets the hyperstack bar's rows.
    shape: Shape,
    layout: WorkspaceLayout,
}

/// Ask how to arrange several images, then queue them for loading or open the hyperstack
/// importer.
#[expect(
    clippy::future_not_send,
    reason = "Native dialogs run on GPUI's main-thread window context"
)]
async fn load_images(
    viewer: WeakEntity<PrimaryViewer>,
    files: Vec<PathBuf>,
    cx: &mut AsyncWindowContext,
) {
    let choice = if files.len() > 1 {
        let Some(choice) = ask_image_arrangement(cx, files.len()).await else {
            return;
        };
        choice
    } else {
        ImportChoice::Channels
    };
    if let Err(e) = viewer.update_in(cx, |viewer, window, cx| match choice {
        ImportChoice::Channels => {
            viewer.send_load(files, ImageArrangement::Channels, false, window, cx);
        }
        ImportChoice::Stack => viewer.send_load(files, ImageArrangement::Stack, false, window, cx),
        ImportChoice::Hyperstack => viewer.open_hyperstack_importer(files, window, cx),
    }) {
        eprintln!("Failed to load images: {e}");
    }
}

impl PrimaryViewer {
    /// Return the available image canvas dimensions.
    fn canvas_size(&self, window: &Window) -> gpui::Size<Pixels> {
        self.layout.canvas_size(window.viewport_size())
    }

    /// Toggle sidebar visibility and update the image viewport.
    fn toggle_sidebar(&mut self, _: &ToggleSidebar, window: &mut Window, cx: &mut Context<Self>) {
        self.layout.sidebar_visible = !self.layout.sidebar_visible;
        if !self.layout.sidebar_visible {
            self.annotation_panel
                .update(cx, AnnotationPanel::cancel_rename);
        }
        self.pressed_keys.clear();
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Show the sidebar on `tab`, ending any layer rename when leaving Annotations and focusing
    /// the annotation panel when it opens.
    fn show_sidebar_tab(&mut self, tab: SidebarTab, window: &mut Window, cx: &mut Context<Self>) {
        if tab != SidebarTab::Annotations {
            self.annotation_panel
                .update(cx, AnnotationPanel::cancel_rename);
        }
        self.layout.sidebar_visible = true;
        self.layout.sidebar_tab = tab;
        self.pressed_keys.clear();
        if tab == SidebarTab::Annotations {
            let focus = self.annotation_panel.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    /// Send an annotation command tied to the displayed frame.
    fn send_annotation_command(&self, command: AnnotationCommand) {
        if let Some(target) = self.canvas_target {
            send_annotation_command(&self.command_sender, target, command);
        }
    }

    /// Send the annotation command built from the displayed snapshot, returning whether one
    /// applied.
    fn send_snapshot_command(
        &self,
        build: impl FnOnce(&AnnotationSnapshot) -> Option<AnnotationCommand>,
    ) -> bool {
        let command = build(&self.annotations);
        let applies = command.is_some() && self.canvas_target.is_some();
        if let Some(command) = command {
            self.send_annotation_command(command);
        }
        applies
    }

    /// Switch the canvas to a manual annotation tool, or to the pointer for `None`, unless
    /// segmentation labeling owns the canvas.
    fn set_annotation_mode(&self, mode: Option<ManualAnnotationTool>) {
        if !self.segmentation_labeling {
            self.send_annotation_command(AnnotationCommand::SetMode(mode));
        }
    }

    /// Prompt for a pipeline archive to save or open.
    fn open_pipeline_dialog(&self, save: bool, window: &Window, cx: &mut Context<Self>) {
        self.sidebar.update(cx, |_, cx| {
            ToolSidebar::pipeline_file(save, window, cx);
        });
    }

    /// Build a single button for the left-hand canvas tool strip.
    fn render_canvas_tool_button(
        &self,
        id: &'static str,
        label: &'static str,
        icon: Icon,
        mode: Option<ManualAnnotationTool>,
        cx: &Context<Self>,
    ) -> Button {
        let selected = self.annotations.mode == mode;
        Button::new(id)
            .variant(ButtonVariant::Ghost)
            .icon(icon, label)
            .tooltip_text(label)
            .selected(selected && !self.segmentation_labeling)
            .disabled(
                self.segmentation_labeling || (mode.is_some() && self.canvas_target.is_none()),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.set_annotation_mode(mode);
                this.focus_handle.focus(window, cx);
            }))
    }

    /// Build the editing modes independently of the active right-hand tab.
    fn render_canvas_toolbar(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let divider = || div().w(px(22.)).h(px(1.)).my_1().bg(theme::BORDER_MUTED);
        div()
            .id("canvas-toolbar")
            .flex()
            .flex_none()
            .flex_col()
            .items_center()
            .gap_1()
            .w(px(CANVAS_TOOLBAR_WIDTH))
            .py_2()
            .border_r_1()
            .border_color(theme::BORDER_MUTED)
            .child(self.render_canvas_tool_button(
                "canvas-pointer",
                "Pointer",
                Icon::cursor(),
                None,
                cx,
            ))
            .child(divider())
            .child(self.render_canvas_tool_button(
                "place-count",
                "Place count",
                Icon::place_count(),
                Some(ManualAnnotationTool::PlaceCount),
                cx,
            ))
            .child(self.render_canvas_tool_button(
                "delete-count",
                "Delete count",
                Icon::delete_count(),
                Some(ManualAnnotationTool::DeleteCount),
                cx,
            ))
            .child(self.render_canvas_tool_button(
                "lasso-counts",
                "Lasso delete counts",
                Icon::lasso_counts(),
                Some(ManualAnnotationTool::LassoCounts),
                cx,
            ))
            .child(divider())
            .child(self.render_canvas_tool_button(
                "smart-trace",
                "Smart trace",
                Icon::smart_trace(),
                Some(ManualAnnotationTool::SmartTrace),
                cx,
            ))
    }

    /// Build the shared right-hand tabs while keeping both sidebar views alive.
    fn render_workspace_sidebar(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let tab = self.layout.sidebar_tab;
        let tabs = [
            (SidebarTab::Pipeline, "sidebar-tab-pipeline", "Pipeline"),
            (
                SidebarTab::Annotations,
                "sidebar-tab-annotations",
                "Annotations",
            ),
        ];
        div()
            .id("workspace-sidebar")
            .flex()
            .flex_col()
            .flex_none()
            .h_full()
            .w(px(self.layout.sidebar_width))
            .min_h_0()
            .child(
                div()
                    .h(px(TOOLBAR_HEIGHT))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .px_2()
                    .border_b_1()
                    .border_color(theme::BORDER_MUTED)
                    .child(
                        tool_panel::segmented().children(tabs.map(|(value, id, label)| {
                            Button::new(id)
                                .variant(ButtonVariant::Ghost)
                                .compact()
                                .selected(tab == value)
                                .label(label)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.show_sidebar_tab(value, window, cx);
                                }))
                        })),
                    )
                    .child(self.render_sidebar_header_actions(tab, cx)),
            )
            .child(div().flex_1().min_h_0().overflow_hidden().child(match tab {
                SidebarTab::Pipeline => self.sidebar.clone().into_any_element(),
                SidebarTab::Annotations => self.annotation_panel.clone().into_any_element(),
            }))
    }

    /// Build the Load/Save buttons corresponding to the active sidebar tab.
    fn render_sidebar_header_actions(
        &self,
        tab: SidebarTab,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        match tab {
            SidebarTab::Pipeline => {
                div()
                    .flex()
                    .gap_1()
                    .children([(false, "Load"), (true, "Save")].map(|(save, label)| {
                        Button::new(if save {
                            "save-pipeline"
                        } else {
                            "load-pipeline"
                        })
                        .variant(ButtonVariant::Ghost)
                        .compact()
                        .label(label)
                        .tooltip_text(format!("{label} pipeline"))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.open_pipeline_dialog(save, window, cx);
                            },
                        ))
                    }))
            }
            SidebarTab::Annotations => {
                let panel = self.annotation_panel.read(cx);
                let can_load = panel.can_load();
                let can_save = panel.can_save();
                div()
                    .flex()
                    .gap_1()
                    .child(
                        Button::new("load-annotations")
                            .variant(ButtonVariant::Ghost)
                            .compact()
                            .label("Load")
                            .tooltip_text("Load annotations")
                            .disabled(!can_load)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.annotation_panel.update(cx, |panel, cx| {
                                    panel.open_load_dialog(window, cx);
                                });
                            })),
                    )
                    .child(
                        Button::new("save-annotations")
                            .variant(ButtonVariant::Ghost)
                            .compact()
                            .label("Save")
                            .tooltip_text("Save selected layer")
                            .disabled(!can_save)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.annotation_panel.update(cx, |panel, cx| {
                                    panel.open_save_dialog(window, cx);
                                });
                            })),
                    )
            }
        }
    }

    /// Fit the image within the current canvas.
    fn fit_image(&mut self, _: &ZoomFit, window: &mut Window, cx: &mut Context<Self>) {
        let viewport = self.canvas_size(window);
        let width = f32::from(Pixels::from(self.original_width));
        let height = f32::from(Pixels::from(self.original_height));
        self.zoom_level = ((f32::from(viewport.width) - 48.0) / width.max(1.0))
            .min((f32::from(viewport.height) - 48.0) / height.max(1.0))
            .clamp(0.01, 50.0);
        self.pan_x = width.mul_add(-self.zoom_level, f32::from(viewport.width)) / 2.0;
        self.pan_y = height.mul_add(-self.zoom_level, f32::from(viewport.height)) / 2.0;
        cx.notify();
    }

    /// Build the toolbar for the main view.
    fn render_toolbar(&self) -> impl IntoElement + use<> {
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap_3()
            .h(px(TOOLBAR_HEIGHT))
            .px_3()
            .border_b_1()
            .border_color(gui::theme::BORDER_MUTED)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(workspace_button("open-images", "Open", OpenFile))
                    .child(workspace_button("save-image", "Export", SaveImage)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(workspace_icon_button(
                        "zoom-out",
                        Icon::minus(),
                        "Zoom out",
                        ZoomOut,
                    ))
                    .child(
                        div()
                            .w(px(48.))
                            .text_center()
                            .text_xs()
                            .text_color(gui::theme::TEXT_MUTED)
                            .child(format!("{:.0}%", self.zoom_level * 100.0)),
                    )
                    .child(workspace_icon_button(
                        "zoom-in",
                        Icon::plus(),
                        "Zoom in",
                        ZoomIn,
                    ))
                    .child(workspace_button("zoom-fit", "Fit", ZoomFit))
                    .child(div().mx_2().h(px(16.)).w(px(1.)).bg(gui::theme::BORDER))
                    .child(workspace_button(
                        "commands",
                        label_with_shortcut("Commands", &ToggleCommandPalette),
                        ToggleCommandPalette,
                    ))
                    .child(workspace_button(
                        "toggle-properties",
                        if self.layout.sidebar_visible {
                            "Hide inspector"
                        } else {
                            "Show inspector"
                        },
                        ToggleSidebar,
                    )),
            )
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Keep viewer message polling and dispatch in one task"
    )]
    /// Poll backend events and output frames to update the viewer.
    pub fn process_messages(&self, window: &Window, cx: &Context<Self>) {
        let mut receiver = self.command_receiver.resubscribe();
        let mut output_frames = self.output_frame_receiver.clone();

        // Request initial overlays
        if let Err(e) = self.command_sender.send(PipelineCommand::RequestOverlays) {
            eprintln!("Failed to request overlays: {e}");
        }

        let (reply, input_change_subscription) = oneshot::channel();
        let _ = self
            .command_sender
            .send(PipelineCommand::SubscribeInputChange(reply));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(mut receiver) = input_change_subscription.await else {
                return;
            };
            let mut prompted_id = None;
            loop {
                let confirmation = receiver.borrow_and_update().clone();
                if let Some(confirmation) = confirmation
                    && prompted_id != Some(confirmation.id)
                {
                    prompted_id = Some(confirmation.id);
                    if this
                        .update_in(cx, |this, window, cx| {
                            this.prompt_input_change(confirmation, window, cx);
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                if receiver.changed().await.is_err() {
                    break;
                }
            }
        })
        .detach();

        cx.spawn_in(window, async move |this, cx| {
            let mut closed = false;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(33))
                    .await;

                let mut latest_output = None;
                let mut latest_overlays = None;
                let mut latest_snap = None;
                let mut toasts = Vec::new();
                let mut latest_lost_channels = None;
                let mut activity_events = Vec::new();

                loop {
                    match receiver.try_recv() {
                        Ok(msg) => match msg {
                            FrontendMessage::UserFeedback(text, level) => {
                                toasts.push((text, level));
                            }
                            FrontendMessage::ReturnOverlays(overlays) => {
                                latest_overlays = Some(overlays);
                            }
                            FrontendMessage::SnapToPosition(x, y) => latest_snap = Some((x, y)),
                            FrontendMessage::PipelineProgress(progress) => {
                                activity_events.push(Some(progress));
                            }
                            FrontendMessage::PipelineFinished => activity_events.push(None),
                            FrontendMessage::LostChannelsWarning(text) => {
                                latest_lost_channels = Some(text);
                            }
                            FrontendMessage::ToolEvent { event, .. } => match *event {
                                FrontendMessage::UserFeedback(text, level) => {
                                    toasts.push((text, level));
                                }
                                FrontendMessage::SnapToPosition(x, y) => latest_snap = Some((x, y)),
                                _ => {}
                            },
                        },
                        Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                        Err(broadcast::error::TryRecvError::Empty) => break,
                        Err(broadcast::error::TryRecvError::Closed) => {
                            closed = true;
                            break;
                        }
                    }
                }

                if output_frames.has_changed().unwrap_or(false) {
                    latest_output = Some(output_frames.borrow_and_update().clone());
                }

                if latest_output.is_none()
                    && latest_overlays.is_none()
                    && latest_snap.is_none()
                    && toasts.is_empty()
                    && latest_lost_channels.is_none()
                    && activity_events.is_empty()
                {
                    if closed {
                        break;
                    }
                    continue;
                }

                let result = this.update_in(cx, |this, window, cx| {
                    for (text, level) in toasts {
                        this.add_toast(text, level, cx);
                    }
                    if let Some(text) = latest_lost_channels {
                        this.show_lost_channels_toast(text, cx);
                    }
                    for event in activity_events {
                        match event {
                            Some(progress) => this.pipeline_progress(&progress, cx),
                            None => this.pipeline_finished(cx),
                        }
                    }
                    match latest_output {
                        Some(Some(frame)) => this.show_output(frame, window, cx),
                        Some(None) => this.clear_output(cx),
                        None => {}
                    }
                    if let Some(overlays) = latest_overlays {
                        let masks: HashMap<_, _> = overlays
                            .all_elements()
                            .enumerate()
                            .filter_map(|(index, element)| match element {
                                OverlayElement::ImageMask {
                                    image: Some(image), ..
                                } => Some((index, image.clone())),
                                _ => None,
                            })
                            .collect();
                        this.annotation_images.retain(|key, (_, rendered)| {
                            if masks.contains_key(key) {
                                true
                            } else {
                                let _ = window.drop_image(rendered.clone());
                                false
                            }
                        });
                        for (key, mask) in masks {
                            if this
                                .annotation_images
                                .get(&key)
                                .is_some_and(|(old, _)| Arc::ptr_eq(old, &mask))
                            {
                                continue;
                            }
                            if let Some((_, old)) = this.annotation_images.remove(&key) {
                                let _ = window.drop_image(old);
                            }
                            let rendered =
                                Arc::new(RenderImage::new(vec![Frame::new((*mask).clone())]));
                            this.annotation_images.insert(key, (mask, rendered));
                        }
                        this.overlays = overlays;
                    }
                    if let Some((x, y)) = latest_snap {
                        this.snap_target = Some((x, y));
                    }
                    cx.notify();
                });

                // The only update failure is the viewer being gone (window
                // closed).
                if result.is_err() || closed {
                    break;
                }
            }
        })
        .detach();
    }

    /// Prompt the user to confirm resetting downstream tools for a pending pipeline edit.
    fn prompt_input_change(
        &self,
        confirmation: InputChangeConfirmation,
        window: &Window,
        cx: &Context<Self>,
    ) {
        let sender = self.command_sender.clone();
        cx.spawn_in(window, async move |_, cx| {
            let confirmed = confirm_input_change(cx, &confirmation).await;
            let _ = sender.send(PipelineCommand::ResolveInputChange {
                id: confirmation.id,
                confirmed,
            });
        })
        .detach();
    }

    /// Display a processed image and refresh the hyperstack bar and canvas overlays.
    fn show_output(&mut self, frame: OutputFrame, window: &mut Window, cx: &mut Context<Self>) {
        let target = frame.get_canvas_target();
        let previous_generation = self.canvas_target.map(|canvas| canvas.load_generation);
        // Within one load the hyperstack bar leads and frames follow it, so a frame still in
        // flight cannot pull a slider back to an earlier image.
        if previous_generation != Some(target.load_generation) || self.shape != frame.geometry.shape
        {
            self.set_hyperstack_view(frame.coordinates, frame.geometry.shape, cx);
        }
        self.output_is_current = frame.is_current;
        self.canvas_target = Some(target);
        self.annotations = frame.annotations;
        self.segmentation_labeling = frame.segmentation_labeling;
        self.annotation_panel.update(cx, |panel, cx| {
            panel.show(target, self.annotations.clone(), frame.is_current, cx);
        });
        if ptr::eq(self.displayed_frame.as_ptr(), Arc::as_ptr(&frame.image)) {
            cx.notify();
            return;
        }
        self.displayed_frame = Arc::downgrade(&frame.image);
        let img_data = Arc::new(RenderImage::new(vec![Frame::new(Arc::unwrap_or_clone(
            frame.image,
        ))]));
        let new_width = u32::try_from(img_data.size(0).width.0).unwrap_or_default();
        let new_height = u32::try_from(img_data.size(0).height.0).unwrap_or_default();

        // Center the viewport on the new image unless its dimensions match the
        // current one (then it's just a reprocessed frame; keep the camera put).
        if (new_width != self.original_width || new_height != self.original_height)
            && let Some(viewport) = self.last_viewport_size
        {
            self.pan_x = (f32::from(gpui::Pixels::from(new_width)) / 2.0)
                .mul_add(-self.zoom_level, f32::from(viewport.width) / 2.0);
            self.pan_y = (f32::from(gpui::Pixels::from(new_height)) / 2.0)
                .mul_add(-self.zoom_level, f32::from(viewport.height) / 2.0);
        }

        self.original_width = new_width;
        self.original_height = new_height;
        let previous = mem::replace(&mut self.display_image, ImageSource::Render(img_data));

        if let ImageSource::Render(previous) = previous
            && let Err(e) = window.drop_image(previous)
        {
            eprintln!("Failed to release previous frame from the sprite atlas: {e}");
        }

        cx.notify();

        if let Err(e) = self.command_sender.send(PipelineCommand::RequestOverlays) {
            eprintln!("Failed to request overlays after image update: {e}");
        }
    }

    /// Return the canvas and hyperstack bar to their empty state once a new load discards the
    /// displayed output.
    fn clear_output(&mut self, cx: &mut Context<Self>) {
        self.set_hyperstack_view(Coordinates::default(), Shape::default(), cx);
        self.output_is_current = false;
        self.displayed_frame = Weak::new();
        self.canvas_target = None;
        self.canvas_gesture = None;
        self.annotations = Arc::default();
        self.segmentation_labeling = false;
        self.annotation_panel.update(cx, AnnotationPanel::clear);
        cx.notify();
    }

    /// Show the hyperstack bar for `shape` with `coordinates` selected, sizing the status bar
    /// to its rows.
    fn set_hyperstack_view(
        &mut self,
        coordinates: Coordinates,
        shape: Shape,
        cx: &mut Context<Self>,
    ) {
        self.shape = shape;
        self.hyperstack_bar.update(cx, |bar, cx| {
            bar.set_view(coordinates, shape, cx);
        });
        self.layout.status_bar_rows = self.hyperstack_bar.read(cx).get_row_count();
    }

    /// Update busy indicators and progress from a pipeline event.
    fn pipeline_progress(&mut self, progress: &PipelineProgress, cx: &Context<Self>) {
        let label = progress.name.clone();
        // A single plane's 0/1 count says less than the pulsing bar it would replace.
        let planes = progress.planes.filter(|planes| planes.total > 1);
        if let Some(activity) = &mut self.activity {
            activity.label = label;
            activity.stage = progress.stage;
            activity.total = progress.total;
            activity.planes = planes;
            activity.finishing = false;
            return;
        }

        self.activity = Some(PipelineActivity {
            label,
            stage: progress.stage,
            total: progress.total,
            planes,
            shown: false,
            finishing: false,
        });
        self.activity_epoch = self.activity_epoch.wrapping_add(1);
        let epoch = self.activity_epoch;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ACTIVITY_SHOW_DELAY).await;
            this.update(cx, |this, cx| {
                if this.activity_epoch != epoch {
                    return;
                }
                if let Some(activity) = &mut this.activity {
                    activity.shown = true;
                    set_pipeline_busy(cx, true);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Clear pipeline progress and busy indicators.
    fn pipeline_finished(&mut self, cx: &Context<Self>) {
        let Some(activity) = &mut self.activity else {
            return;
        };
        if !activity.shown {
            self.activity = None;
            self.activity_epoch = self.activity_epoch.wrapping_add(1);
            return;
        }

        activity.finishing = true;
        let epoch = self.activity_epoch;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ACTIVITY_LINGER).await;
            this.update(cx, |this, cx| {
                let still_finishing = this.activity.as_ref().is_some_and(|a| a.finishing);
                if this.activity_epoch == epoch && still_finishing {
                    this.activity = None;
                    this.activity_epoch = this.activity_epoch.wrapping_add(1);
                    set_pipeline_busy(cx, false);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Show a temporary notification at the requested feedback level and return it.
    fn add_toast(
        &mut self,
        text: String,
        level: FeedbackLevel,
        cx: &mut Context<Self>,
    ) -> Entity<FeedbackModal> {
        println!("Toast added {text}");
        let modal = cx.new(|cx| {
            let mut modal = FeedbackModal::new(text, level);
            modal.enable_auto_close(cx);
            modal
        });
        self.toasts
            .retain(|toast| !toast.read(cx).marked_for_deletion);
        self.toasts.push(modal.clone());
        cx.notify();
        modal
    }

    /// Show a lost-channel warning, replacing the text of one still on screen and restarting
    /// its countdown instead of stacking another toast.
    fn show_lost_channels_toast(&mut self, text: String, cx: &mut Context<Self>) {
        if let Some(toast) = self
            .lost_channels_toast
            .as_ref()
            .filter(|toast| !toast.read(cx).marked_for_deletion)
        {
            toast.update(cx, |toast, cx| toast.restart(text, cx));
        } else {
            self.lost_channels_toast = Some(self.add_toast(text, FeedbackLevel::Warning, cx));
        }
    }

    /// Prompt for input images and queue them for loading.
    fn open_file_dialog(window: &Window, cx: &Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let files = FileDialog::new()
                .add_filter("image", &["tif", "tiff", "png", "jpg", "jpeg", "bmp"])
                .set_directory("~/")
                .pick_files();

            if let Some(files) = files {
                load_images(this, files, cx).await;
            }
        })
        .detach();
    }

    /// Ask which images to export when several are loaded, then prompt for an output path
    /// and request the processed output be saved.
    fn handle_save_image(&mut self, _: &SaveImage, window: &mut Window, cx: &mut Context<Self>) {
        let sender_p = self.command_sender.clone();
        let shape = self.shape;

        cx.spawn_in(window, async move |this, cx| {
            let scope = if shape.holds_several_images() {
                let Some(scope) = ask_export_scope(cx, shape).await else {
                    return;
                };
                scope
            } else {
                ExportScope::CurrentView
            };
            let dialog = FileDialog::new().set_directory("~/");
            let output_file = match scope {
                ExportScope::CurrentView | ExportScope::CompositeView => dialog
                    .add_filter("image", &["tif", "tiff", "png", "jpg", "jpeg", "bmp"])
                    .save_file(),
                ExportScope::AllViews => dialog.add_filter("ZIP archive", &["zip"]).save_file(),
            };

            if let Some(path) = output_file {
                let (reply, result) = oneshot::channel();
                if sender_p
                    .send(PipelineCommand::SaveOutput { path, scope, reply })
                    .is_ok()
                {
                    let result = result.await;
                    let _ = this.update(cx, |this, cx| {
                        let (text, level) = match result {
                            Ok(Ok(())) => (
                                match scope {
                                    ExportScope::CurrentView | ExportScope::CompositeView => {
                                        "Image saved successfully"
                                    }
                                    ExportScope::AllViews => "Images saved successfully",
                                }
                                .to_string(),
                                FeedbackLevel::Success,
                            ),
                            Ok(Err(error)) => (error, FeedbackLevel::Error),
                            Err(error) => (error.to_string(), FeedbackLevel::Error),
                        };
                        this.add_toast(text, level, cx);
                    });
                }
            }
        })
        .detach();
    }

    /// Increase image magnification around the canvas center.
    fn zoom_in(&mut self, window: &Window, cx: &mut Context<Self>) {
        let old_zoom = self.zoom_level;
        self.zoom_level *= 1.25;
        self.adjust_pan_for_center_zoom(window, old_zoom, self.zoom_level);
        cx.notify();
    }

    /// Decrease image magnification around the canvas center.
    fn zoom_out(&mut self, window: &Window, cx: &mut Context<Self>) {
        let old_zoom = self.zoom_level;
        self.zoom_level /= 1.25;
        self.adjust_pan_for_center_zoom(window, old_zoom, self.zoom_level);
        cx.notify();
    }

    /// Apply the new pan for center zoom while retaining the other settings.
    fn adjust_pan_for_center_zoom(&mut self, window: &Window, old_zoom: f32, new_zoom: f32) {
        let viewport = self.canvas_size(window);
        let center = Point::new(
            px(f32::from(viewport.width) / 2.0),
            px(f32::from(viewport.height) / 2.0),
        );
        self.adjust_pan_around_point(center, old_zoom, new_zoom);
    }

    /// Apply the new pan around point while retaining the other settings.
    fn adjust_pan_around_point(&mut self, center: Point<Pixels>, old_zoom: f32, new_zoom: f32) {
        let center_x = center.x;
        let center_y = center.y;

        // Find the point in image coordinates that's currently at center
        let image_center_x = (f32::from(center_x) - self.pan_x) / old_zoom;
        let image_center_y = (f32::from(center_y) - self.pan_y) / old_zoom;

        // Adjust pan so this same point remains at center with new zoom
        self.pan_x = image_center_x.mul_add(-new_zoom, f32::from(center_x));
        self.pan_y = image_center_y.mul_add(-new_zoom, f32::from(center_y));
    }

    /// Apply scroll input to image zoom or pan.
    fn on_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta_y = match event.delta {
            gpui::ScrollDelta::Pixels(point) => f32::from(point.y),
            gpui::ScrollDelta::Lines(point) => point.y * 40.0,
        };

        if delta_y == 0.0 {
            return;
        }

        let old_zoom = self.zoom_level;
        let scale = 1.0035f32.powf(delta_y);
        self.zoom_level *= scale;

        // Clamp zoom level to reasonable bounds
        self.zoom_level = self.zoom_level.clamp(0.1, 50.0);

        let canvas_position = WorkspaceLayout::canvas_position(event.position);
        self.adjust_pan_around_point(canvas_position, old_zoom, self.zoom_level);
        cx.notify();
    }

    /// Handle the action that increases image magnification.
    fn handle_zoom_in(&mut self, _: &ZoomIn, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_in(window, cx);
    }

    /// Handle the action that decreases image magnification.
    fn handle_zoom_out(&mut self, _: &ZoomOut, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_out(window, cx);
    }

    /// Move the image according to held navigation keys and elapsed time.
    fn apply_held_pan(&mut self, dt: f32, cx: &mut Context<Self>) {
        let mut dx: f32 = 0.0;
        let mut dy: f32 = 0.0;

        if self.pressed_keys.contains("a") {
            dx += 1.0;
        }
        if self.pressed_keys.contains("d") {
            dx -= 1.0;
        }
        if self.pressed_keys.contains("w") {
            dy += 1.0;
        }
        if self.pressed_keys.contains("s") {
            dy -= 1.0;
        }

        let length = dx.hypot(dy);
        if length > 0.0 {
            // Normalize such that diagonal movement is not faster
            self.pan_x = (dx / length * MOVEMENT_SPEED).mul_add(dt, self.pan_x);
            self.pan_y = (dy / length * MOVEMENT_SPEED).mul_add(dt, self.pan_y);
            cx.notify();
        }
    }

    /// Animate image panning while navigation keys remain held.
    fn start_pan_loop(&mut self, window: &Window, cx: &Context<Self>) {
        if self.pan_loop_running {
            return;
        }
        self.pan_loop_running = true;

        cx.spawn_in(window, async move |this, cx| {
            let mut last_tick = std::time::Instant::now();
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;

                let now = std::time::Instant::now();
                let dt = now.duration_since(last_tick).as_secs_f32();
                last_tick = now;

                let done = this.update(cx, |this, cx| {
                    if this.pressed_keys.is_empty() {
                        this.pan_loop_running = false;
                        return true;
                    }
                    this.apply_held_pan(dt, cx);
                    false
                });

                match done {
                    Ok(false) => {}
                    _ => break,
                }
            }
        })
        .detach();
    }

    /// Start panning while a WASD key is held on the canvas.
    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Don't handle keys as panning when pallete is open.
        if self.palette.is_some() || !self.focus_handle.is_focused(window) {
            return;
        }
        if event.keystroke.modifiers.modified() || event.prefer_character_input {
            return;
        }
        let key = &event.keystroke.key;
        if matches!(key.as_str(), "w" | "a" | "s" | "d") {
            self.pressed_keys.insert(key.clone());
            self.start_pan_loop(window, cx);
        }
    }

    /// Update interaction state when keyboard modifiers change.
    fn on_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if event.modifiers.modified() {
            self.pressed_keys.clear();
        }
    }

    /// Confirm loss of annotations before queueing this image arrangement.
    fn send_load(
        &self,
        files: Vec<PathBuf>,
        arrangement: ImageArrangement,
        close_importer: bool,
        window: &Window,
        cx: &Context<Self>,
    ) {
        let confirmation = self.annotations.load_confirmation;
        let sender = self.command_sender.clone();
        cx.spawn_in(window, async move |this, cx| {
            if confirmation.is_some() && !confirm_discard_annotations(cx).await {
                return;
            }
            if close_importer {
                let _ = this.update_in(cx, |viewer, window, cx| {
                    viewer.importer = None;
                    viewer.focus_handle.focus(window, cx);
                    cx.notify();
                });
            }
            let _ = sender.send(PipelineCommand::Load {
                files,
                arrangement,
                confirmed_annotations: confirmation,
                reply: oneshot::channel().0,
            });
        })
        .detach();
    }

    /// Open the hyperstack importer.
    fn open_hyperstack_importer(
        &mut self,
        files: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let file_names = match collect_file_names(&files) {
            Ok(file_names) => file_names,
            Err(error) => {
                self.add_toast(error.to_string(), FeedbackLevel::Error, cx);
                return;
            }
        };
        self.pressed_keys.clear();
        let importer = cx.new(|cx| HyperstackImporter::new(files, file_names, cx));
        cx.subscribe_in(
            &importer,
            window,
            |viewer, _importer, event: &ImporterClosed, window, cx| match event {
                ImporterClosed::Imported { files, arrangement } => {
                    viewer.send_load(files.clone(), arrangement.clone(), true, window, cx);
                }
                ImporterClosed::Cancelled => {
                    viewer.importer = None;
                    viewer.focus_handle.focus(window, cx);
                    cx.notify();
                }
            },
        )
        .detach();
        window.focus(&importer.focus_handle(cx), cx);
        self.importer = Some(importer);
        cx.notify();
    }

    /// Open or close the command palette.
    fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.is_some() {
            self.close_palette(window, cx);
            return;
        }
        self.pressed_keys.clear();

        let commands = self.commands.clone();
        let palette = cx.new(|cx| CommandPalette::new(commands, cx));
        cx.subscribe_in(
            &palette,
            window,
            |viewer, _palette, _: &PaletteDismissed, window, cx| viewer.close_palette(window, cx),
        )
        .detach();

        self.focus_before_palette = window.focused(cx);
        window.focus(&palette.read(cx).focus_handle(cx), cx);
        self.palette = Some(palette);
        cx.notify();
    }

    /// Close the command palette and return focus to where it was, such as the importer.
    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.take().is_none() {
            return;
        }
        match self.focus_before_palette.take() {
            Some(previous) => window.focus(&previous, cx),
            None => self.focus_handle.focus(window, cx),
        }
        cx.notify();
    }

    /// Stop navigation for a released key.
    fn on_key_up(&mut self, event: &KeyUpEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        let key = &event.keystroke.key;
        if matches!(key.as_str(), "w" | "a" | "s" | "d") {
            self.pressed_keys.remove(key);
        }
    }

    // Helper method to convert screen coordinates to image coordinates
    /// Convert a screen position to an in-bounds image pixel.
    fn screen_to_image_coords(&self, screen_x: f32, screen_y: f32) -> Option<(u64, u64)> {
        let coords = (*self
            .img_coords
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner))?;
        // Preserve integer image dimensions exactly in f64 during hit testing.
        let relative_x =
            (f64::from(screen_x) - f64::from(coords.origin.x)) / f64::from(coords.size.width);
        let relative_y =
            (f64::from(screen_y) - f64::from(coords.origin.y)) / f64::from(coords.size.height);
        if self.original_width == 0
            || self.original_height == 0
            || !(0.0..1.0).contains(&relative_x)
            || !(0.0..1.0).contains(&relative_y)
        {
            return None;
        }
        let x = (relative_x * f64::from(self.original_width))
            .floor()
            .to_u64()?;
        let y = (relative_y * f64::from(self.original_height))
            .floor()
            .to_u64()?;
        (x < u64::from(self.original_width) && y < u64::from(self.original_height))
            .then_some((x, y))
    }

    /// Capture the initiating frame before delivering the first drag event.
    fn start_canvas_gesture(
        &mut self,
        event: &MouseDownEvent,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        let Some(target) = self.canvas_target else {
            return;
        };
        let Some((x, y)) =
            self.screen_to_image_coords(f32::from(event.position.x), f32::from(event.position.y))
        else {
            return;
        };
        self.canvas_gesture = Some(CanvasGesture {
            target,
            origin: event.position,
            dragged: false,
        });
        let _ = self
            .command_sender
            .send(PipelineCommand::InteractionStart(x, y, target));
    }

    /// Forward moves to the frame that received the corresponding mouse-down.
    fn move_canvas_gesture(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        if self.canvas_gesture.is_none() {
            return;
        }
        if !event.dragging() {
            self.end_canvas_gesture(None);
            return;
        }
        let Some(gesture) = &mut self.canvas_gesture else {
            return;
        };
        gesture.dragged |= (f32::from(event.position.x) - f32::from(gesture.origin.x)).abs() > 3.0
            || (f32::from(event.position.y) - f32::from(gesture.origin.y)).abs() > 3.0;
        let target = gesture.target;
        if self.canvas_target == Some(target)
            && let Some((x, y)) = self
                .screen_to_image_coords(f32::from(event.position.x), f32::from(event.position.y))
        {
            let _ = self
                .command_sender
                .send(PipelineCommand::InteractionMove(x, y, target));
        }
    }

    /// Finish the captured gesture and emit a click only for a compatible stationary release.
    fn end_canvas_gesture(&mut self, position: Option<Point<Pixels>>) {
        let Some(gesture) = self.canvas_gesture.take() else {
            return;
        };
        let _ = self
            .command_sender
            .send(PipelineCommand::InteractionEnd(gesture.target));
        if !gesture.dragged
            && !self.segmentation_labeling
            && self.canvas_target == Some(gesture.target)
            && let Some(position) = position
            && let Some((x, y)) =
                self.screen_to_image_coords(f32::from(position.x), f32::from(position.y))
        {
            let _ = self
                .command_sender
                .send(PipelineCommand::HandleClick(x, y, gesture.target));
        }
    }

    /// Draw annotations above the tool overlays without changing tool image-mask indices.
    fn iter_canvas_overlays(&self) -> impl Iterator<Item = &OverlayElement> {
        self.overlays
            .all_elements()
            .chain(self.annotations.overlays.iter())
    }

    // Render a single overlay element
    /// Build the overlay element for the main view.
    fn render_overlay_element(
        &self,
        (index, element): (usize, &OverlayElement),
    ) -> impl IntoElement + use<> {
        let image_width = num_traits::cast::<u32, f32>(self.original_width.max(1)).unwrap_or(1.);
        let image_height = num_traits::cast::<u32, f32>(self.original_height.max(1)).unwrap_or(1.);
        match element {
            OverlayElement::ImageMask { x, y, opacity, .. } => {
                let Some((mask, rendered)) = self.annotation_images.get(&index) else {
                    return div();
                };
                div()
                    .absolute()
                    .opacity(*opacity)
                    .left(gpui::relative(
                        num_traits::cast::<u32, f32>(*x).unwrap_or(0.) / image_width,
                    ))
                    .top(gpui::relative(
                        num_traits::cast::<u32, f32>(*y).unwrap_or(0.) / image_height,
                    ))
                    .w(gpui::relative(
                        num_traits::cast::<u32, f32>(mask.width()).unwrap_or(0.) / image_width,
                    ))
                    .h(gpui::relative(
                        num_traits::cast::<u32, f32>(mask.height()).unwrap_or(0.) / image_height,
                    ))
                    .child(
                        img(rendered.clone())
                            .use_nearest_filter(true)
                            .object_fit(gpui::ObjectFit::Fill)
                            .size_full(),
                    )
            }
            OverlayElement::Circle {
                x,
                y,
                radius,
                color,
                style,
            } => {
                let gpui_color: gpui::Rgba = (*color).into();

                match style {
                    CircleStyle::Border { width } | CircleStyle::Selected { width } => {
                        let screen_width = width * self.zoom_level;
                        div()
                            .absolute()
                            .left(gpui::relative((x - radius) / image_width))
                            .top(gpui::relative((y - radius) / image_height))
                            .w(gpui::relative(radius * 2.0 / image_width))
                            .h(gpui::relative(radius * 2.0 / image_height))
                            .rounded_full()
                            .border(px(screen_width))
                            .border_color(gpui_color)
                    }
                    CircleStyle::Filled => div()
                        .absolute()
                        .left(gpui::relative((x - radius) / image_width))
                        .top(gpui::relative((y - radius) / image_height))
                        .w(gpui::relative(radius * 2.0 / image_width))
                        .h(gpui::relative(radius * 2.0 / image_height))
                        .rounded_full()
                        .bg(gpui_color),
                }
            }
            OverlayElement::Point {
                x,
                y,
                radius,
                color,
            } => {
                let gpui_color: gpui::Rgba = (*color).into();

                div()
                    .absolute()
                    .left(gpui::relative((x - radius) / image_width))
                    .top(gpui::relative((y - radius) / image_height))
                    .w(gpui::relative(radius * 2.0 / image_width))
                    .h(gpui::relative(radius * 2.0 / image_height))
                    .rounded_full()
                    .bg(gpui_color)
            }
            OverlayElement::Polyline {
                points,
                color,
                stroke_width,
            } => {
                if points.is_empty() {
                    return div();
                }

                let screen_stroke = stroke_width * self.zoom_level;

                // Convert the explicit RGBA overlay color to GPUI.
                let gpui_color: gpui::Rgba = (*color).into();

                gui::polyline::Polyline::new(points.clone(), gpui_color, px(screen_stroke))
                    .with_image_dimensions(self.original_width, self.original_height)
                    .into_element()
            }
            _ => div(), // Placeholder for other element types not yet implemented
        }
    }
}

impl Focusable for PrimaryViewer {
    /// Return the focus handle used for keyboard interaction.
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PrimaryViewer {
    #[expect(
        clippy::too_many_lines,
        reason = "Keep declarative GPUI layout and its event bindings together"
    )]
    /// Build the main view and its interaction handlers.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = self.canvas_size(window);
        if let Some(previous) = self.last_viewport_size {
            // Preserve the image point at the center when resizing or hiding properties.
            self.pan_x += (f32::from(viewport.width) - f32::from(previous.width)) / 2.0;
            self.pan_y += (f32::from(viewport.height) - f32::from(previous.height)) / 2.0;
        }
        self.last_viewport_size = Some(viewport);

        if let Some((x, y)) = self.snap_target.take() {
            self.pan_x = x.mul_add(-self.zoom_level, f32::from(viewport.width) / 2.0);
            self.pan_y = y.mul_add(-self.zoom_level, f32::from(viewport.height) / 2.0);
        }
        if !self.focus_handle.is_focused(window) {
            self.pressed_keys.clear();
        }

        let activity = self.activity.as_ref().filter(|a| a.shown);

        let img = img(self.display_image.clone())
            .use_nearest_filter(true)
            .object_fit(ObjectFit::Fill)
            .size_full();

        let coords = img.coords.clone();
        self.img_coords = coords;

        let img = img
            .on_mouse_down(MouseButton::Left, cx.listener(Self::start_canvas_gesture))
            .on_mouse_move(cx.listener(Self::move_canvas_gesture))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, _| {
                    this.end_canvas_gesture(Some(event.position));
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.end_canvas_gesture(None)),
            );
        let canvas = div()
            .id("image-canvas")
            .relative()
            .key_context("PrimaryViewer")
            .track_focus(&self.focus_handle(cx))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(theme::CANVAS)
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.focus_handle.focus(window, cx);
                }),
            )
            .on_scroll_wheel(cx.listener(Self::on_scroll_wheel))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_key_up(cx.listener(Self::on_key_up))
            .on_modifiers_changed(cx.listener(Self::on_modifiers_changed))
            .on_drop(cx.listener(
                |_this: &mut Self,
                 paths: &ExternalPaths,
                 window: &mut Window,
                 cx: &mut Context<Self>| {
                    let files = paths.paths().to_vec();
                    cx.spawn_in(window, async move |this, cx| {
                        load_images(this, files, cx).await;
                    })
                    .detach();
                },
            ))
            .when(self.canvas_target.is_some(), |el| {
                el.child(
                    div()
                        .absolute()
                        .left(px(self.pan_x))
                        .top(px(self.pan_y))
                        .w(px(num_traits::cast::<u32, f32>(self.original_width)
                            .unwrap_or(0.)
                            * self.zoom_level))
                        .h(px(num_traits::cast::<u32, f32>(self.original_height)
                            .unwrap_or(0.)
                            * self.zoom_level))
                        // One layout establishes the image and every annotation's pixel grid.
                        .child(img)
                        .children(
                            self.iter_canvas_overlays()
                                .enumerate()
                                .map(|element| self.render_overlay_element(element)),
                        ),
                )
            })
            .when(self.canvas_target.is_none(), |el| {
                el.child(
                    div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .text_color(gui::theme::TEXT_MUTED)
                        .child(div().text_sm().child("Drop images here to get started"))
                        .child(workspace_button(
                            "empty-open",
                            label_with_shortcut("Open", &OpenFile),
                            OpenFile,
                        )),
                )
            })
            .child(render_toast_stack(&self.toasts, cx))
            .when(
                self.canvas_target.is_some() && !self.output_is_current,
                |el| {
                    el.child(
                        div()
                            .absolute()
                            .top(px(9.))
                            .left(px(10.))
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(Rgba {
                                a: 0.85,
                                ..theme::CANVAS
                            })
                            .text_xs()
                            .text_color(theme::WARNING)
                            .child(Icon::warning().color(theme::WARNING))
                            .child("Out of date"),
                    )
                },
            )
            .child(self.busy_overlay.clone())
            .children(
                window
                    .pending_input_keystrokes()
                    .and_then(shortcuts::render_pending_shortcuts),
            )
            .when_some(activity, |el, activity| {
                el.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .w_full()
                        .h(px(3.))
                        .bg(gpui::Rgba {
                            a: 0.5,
                            ..gui::theme::SURFACE_DEEP
                        })
                        .child(activity.render_progress_fill()),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(9.))
                        .right(px(10.))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(gpui::Rgba {
                            a: 0.85,
                            ..gui::theme::CANVAS
                        })
                        .text_xs()
                        .text_color(gui::theme::TEXT_MUTED)
                        .child(activity.format_status()),
                )
            });

        let workspace = div()
            .id("workspace")
            // Gives `!Context` binding predicates a context to test wherever focus is.
            .key_context("Workspace")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(gui::theme::WINDOW_BG)
            .text_color(gui::theme::TEXT)
            // Bubble phase, so pickers, rename fields and the importer handle Escape first.
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape"
                    && !event.keystroke.modifiers.modified()
                    && this.importer.is_none()
                    && this.annotations.mode.is_some()
                {
                    this.set_annotation_mode(None);
                    cx.stop_propagation();
                }
            }));
        let workspace = Self::register_view_shortcuts(workspace, cx);
        let workspace = Self::register_pipeline_shortcuts(workspace, cx);
        Self::register_annotation_shortcuts(workspace, cx)
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if this.layout.resizing_sidebar {
                    if event.dragging() {
                        let maximum = (f32::from(window.viewport_size().width) - 240.0)
                            .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
                        this.layout.sidebar_width = (f32::from(window.viewport_size().width)
                            - f32::from(event.position.x))
                        .clamp(SIDEBAR_MIN_WIDTH, maximum);
                    } else {
                        this.layout.resizing_sidebar = false;
                    }
                    cx.notify();
                }
            }))
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.layout.resizing_sidebar {
                        this.layout.resizing_sidebar = false;
                        cx.notify();
                    }
                }),
            )
            .child(self.render_toolbar())
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(self.render_canvas_toolbar(cx))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(canvas)
                            .when(self.layout.status_bar_rows > 0, |column| {
                                column.child(self.hyperstack_bar.clone())
                            }),
                    )
                    .when(self.layout.sidebar_visible, |el| {
                        el.child(
                            div()
                                .id("sidebar-resize")
                                .w(px(SIDEBAR_GRIP_WIDTH))
                                .h_full()
                                .flex_none()
                                .bg(if self.layout.resizing_sidebar {
                                    gui::theme::ACCENT
                                } else {
                                    gui::theme::WINDOW_BG
                                })
                                .cursor_col_resize()
                                .hover(|style| style.bg(gui::theme::ACCENT))
                                .on_mouse_down(
                                    gpui::MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.layout.resizing_sidebar = true;
                                        this.pressed_keys.clear();
                                        cx.notify();
                                    }),
                                ),
                        )
                        .child(self.render_workspace_sidebar(cx))
                    }),
            )
            // Paint the importer and command palette over the complete workspace.
            .when_some(self.importer.clone(), gpui::ParentElement::child)
            .when_some(self.palette.clone(), gpui::ParentElement::child)
    }
}

impl PrimaryViewer {
    /// Handle a shortcut action on the workspace root, which is on the dispatch path of every
    /// focused element, so the shortcut works wherever focus is. It closes the command palette first and does nothing
    /// while the modal hyperstack importer is open.
    fn on_shortcut<A: Action>(
        workspace: Stateful<Div>,
        cx: &Context<Self>,
        handler: impl Fn(&mut Self, &A, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        workspace.on_action(cx.listener(move |this, action: &A, window, cx| {
            if this.importer.is_some() {
                cx.propagate();
                return;
            }
            this.close_palette(window, cx);
            handler(this, action, window, cx);
        }))
    }

    /// Register the system, zoom and sidebar shortcuts.
    fn register_view_shortcuts(workspace: Stateful<Div>, cx: &Context<Self>) -> Stateful<Div> {
        let workspace = Self::on_shortcut(workspace, cx, |_, _: &OpenFile, window, cx| {
            Self::open_file_dialog(window, cx);
        });
        let workspace = Self::on_shortcut(workspace, cx, Self::handle_save_image);
        let workspace = Self::on_shortcut(workspace, cx, Self::handle_zoom_in);
        let workspace = Self::on_shortcut(workspace, cx, Self::handle_zoom_out);
        let workspace = Self::on_shortcut(workspace, cx, Self::fit_image);
        let workspace = Self::on_shortcut(workspace, cx, Self::toggle_sidebar);
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &NextChannel, _, cx| {
            this.hyperstack_bar.update(cx, |bar, cx| {
                bar.step_view(Dimension::C, ListDirection::Down, cx);
            });
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &PreviousChannel, _, cx| {
            this.hyperstack_bar.update(cx, |bar, cx| {
                bar.step_view(Dimension::C, ListDirection::Up, cx);
            });
        });
        let workspace =
            Self::on_shortcut(workspace, cx, |this, _: &ManagerSettings, window, cx| {
                this.show_sidebar_tab(SidebarTab::Pipeline, window, cx);
            });
        Self::on_shortcut(workspace, cx, |this, _: &AnnotationSettings, window, cx| {
            this.show_sidebar_tab(SidebarTab::Annotations, window, cx);
        })
    }

    /// Register the shortcuts that act on the pipeline and its selected tool.
    fn register_pipeline_shortcuts(workspace: Stateful<Div>, cx: &Context<Self>) -> Stateful<Div> {
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &SavePipeline, window, cx| {
            this.open_pipeline_dialog(true, window, cx);
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &OpenPipeline, window, cx| {
            this.open_pipeline_dialog(false, window, cx);
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &SelectNextTool, _, cx| {
            this.sidebar.update(cx, |sidebar, cx| {
                sidebar.select_adjacent_tool(ListDirection::Down, cx);
            });
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &SelectPreviousTool, _, cx| {
            this.sidebar.update(cx, |sidebar, cx| {
                sidebar.select_adjacent_tool(ListDirection::Up, cx);
            });
        });
        let workspace =
            Self::on_shortcut(workspace, cx, |this, _: &OpenAddToolMenu, window, cx| {
                this.show_sidebar_tab(SidebarTab::Pipeline, window, cx);
                this.sidebar
                    .update(cx, |sidebar, cx| sidebar.open_add_menu(window, cx));
            });
        let workspace =
            Self::on_shortcut(workspace, cx, |this, _: &RemoveSelectedTool, window, cx| {
                this.sidebar
                    .update(cx, |sidebar, cx| sidebar.remove_selected_tool(window, cx));
            });
        let workspace = Self::on_shortcut(workspace, cx, |this, action: &SelectToolAt, _, cx| {
            this.sidebar.update(cx, |sidebar, cx| {
                sidebar.select_tool_at(action.index, cx);
            });
        });
        let workspace = Self::on_shortcut(
            workspace,
            cx,
            |this, _: &ToggleSelectedToolEnabled, _, cx| {
                this.sidebar.read(cx).toggle_selected_tool_enabled();
            },
        );
        let workspace = Self::on_shortcut(
            workspace,
            cx,
            |this, action: &ToggleToolInputChannel, _, cx| {
                this.sidebar
                    .read(cx)
                    .toggle_selected_tool_channel(action.channel);
            },
        );
        Self::on_shortcut(
            workspace,
            cx,
            |this, action: &ToggleCompositeChannel, _, cx| {
                this.sidebar
                    .read(cx)
                    .toggle_selected_composite_channel(action.channel);
            },
        )
    }

    /// Register the shortcuts that edit annotation layers, counts and traces.
    fn register_annotation_shortcuts(
        workspace: Stateful<Div>,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &PreviousCount, _, cx| {
            if !this.send_snapshot_command(|snapshot| get_count_navigation_command(snapshot, false))
            {
                cx.propagate();
            }
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &NextCount, _, cx| {
            if !this.send_snapshot_command(|snapshot| get_count_navigation_command(snapshot, true))
            {
                cx.propagate();
            }
        });
        let workspace =
            Self::on_shortcut(workspace, cx, |this, _: &SaveAnnotations, window, cx| {
                this.annotation_panel
                    .update(cx, |panel, cx| panel.open_save_dialog(window, cx));
            });
        let workspace =
            Self::on_shortcut(workspace, cx, |this, _: &LoadAnnotations, window, cx| {
                this.annotation_panel
                    .update(cx, |panel, cx| panel.open_load_dialog(window, cx));
            });
        let workspace =
            Self::on_shortcut(workspace, cx, |this, _: &SelectNextLayer, window, cx| {
                this.show_sidebar_tab(SidebarTab::Annotations, window, cx);
                this.annotation_panel.update(cx, |panel, cx| {
                    panel.select_adjacent_layer(ListDirection::Down, window, cx);
                });
            });
        let workspace = Self::on_shortcut(
            workspace,
            cx,
            |this, _: &SelectPreviousLayer, window, cx| {
                this.show_sidebar_tab(SidebarTab::Annotations, window, cx);
                this.annotation_panel.update(cx, |panel, cx| {
                    panel.select_adjacent_layer(ListDirection::Up, window, cx);
                });
            },
        );
        let workspace =
            Self::on_shortcut(workspace, cx, |this, _: &ToggleLayerVisibility, _, _| {
                this.send_snapshot_command(get_toggle_layer_visibility_command);
            });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &RenameLayer, window, cx| {
            this.show_sidebar_tab(SidebarTab::Annotations, window, cx);
            this.annotation_panel
                .update(cx, |panel, cx| panel.begin_rename_selected(window, cx));
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &ConvertLayerToManual, _, _| {
            let output_current = this.output_is_current;
            this.send_snapshot_command(|snapshot| {
                get_convert_to_manual_command(snapshot, output_current)
            });
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &NewCountLayer, _, _| {
            this.send_annotation_command(AnnotationCommand::CreateLayer(
                AnnotationLayerKind::Counts,
            ));
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &NewTraceLayer, _, _| {
            this.send_annotation_command(AnnotationCommand::CreateLayer(
                AnnotationLayerKind::Traces,
            ));
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &DeleteLayer, window, cx| {
            this.annotation_panel.update(cx, |panel, cx| {
                panel.confirm_delete_selected_layer(window, cx);
            });
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &PlaceCountTool, _, _| {
            this.set_annotation_mode(Some(ManualAnnotationTool::PlaceCount));
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &DeleteCountTool, _, _| {
            this.set_annotation_mode(Some(ManualAnnotationTool::DeleteCount));
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &LassoCountTool, _, _| {
            this.set_annotation_mode(Some(ManualAnnotationTool::LassoCounts));
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &SmartTraceTool, _, _| {
            this.set_annotation_mode(Some(ManualAnnotationTool::SmartTrace));
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &DeleteReviewedCount, _, _| {
            this.send_snapshot_command(get_delete_reviewed_count_command);
        });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &AddCountType, _, _| {
            this.send_snapshot_command(get_add_count_type_command);
        });
        let workspace =
            Self::on_shortcut(workspace, cx, |this, action: &SelectCountTypeAt, _, _| {
                this.send_snapshot_command(|snapshot| {
                    get_select_count_type_command(snapshot, action.index)
                });
            });
        let workspace = Self::on_shortcut(workspace, cx, |this, _: &CommitPath, _, _| {
            this.send_snapshot_command(get_commit_path_command);
        });
        Self::on_shortcut(workspace, cx, |this, _: &DeleteLastDraftSegment, _, _| {
            this.send_snapshot_command(get_delete_last_draft_command);
        })
    }
}

/// Append an action's shortcut to a button label, e.g. "Open  ⌘O".
fn label_with_shortcut(label: &str, action: &dyn Action) -> SharedString {
    get_shortcut_keys(action).map_or_else(
        || SharedString::from(label.to_owned()),
        |keys| format!("{label}  {keys}").into(),
    )
}

/// Build a labeled toolbar button that dispatches an application action.
fn workspace_button(
    id: &'static str,
    label: impl Into<SharedString>,
    action: impl gpui::Action,
) -> impl IntoElement {
    Button::new(id)
        .variant(ButtonVariant::Ghost)
        .compact()
        .label(label)
        .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
}

/// Build an accessible toolbar icon button that dispatches an application action.
fn workspace_icon_button(
    id: &'static str,
    icon: Icon,
    label: &'static str,
    action: impl gpui::Action,
) -> impl IntoElement {
    Button::new(id)
        .variant(ButtonVariant::Ghost)
        .compact()
        .icon(icon, label)
        .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep declarative GPUI layout and its event bindings together"
)]
/// Initialize the application, backend, and primary viewer window.
fn main() -> Result<()> {
    env_logger::init();

    let runtime = Runtime::new()?;
    let (mut pipeline, view_sender, view_recv, output_frames) = runtime.block_on(Pipeline::new())?;

    let pipeline_handle = runtime.spawn(async move {
        loop {
            if let Err(e) = pipeline.process_commands().await {
                eprintln!("Error processing pipeline commands: {e}");
                eprintln!("Pipeline processing failed: {e}");
            }
            tokio::time::sleep(Duration::from_millis(33)).await; // Lock at 30FPS
        }
    });

    // Spawn a task to monitor the pipeline and propagate panics
    runtime.spawn(async move {
        let Err(e) = pipeline_handle.await;
        if e.is_panic() {
            eprintln!("Pipeline task panicked, shutting down application");
            panic::resume_unwind(e.into_panic());
        }
    });

    // GPUI drives its own event loop. Running it inside a single Tokio poll exhausts
    // that poll's cooperative budget and stalls the UI's channel receivers.
    let _runtime_context = runtime.enter();
    gpui_platform::application()
        .with_assets(Assets)
        .run(move |cx: &mut App| {
            cx.on_action(|_: &Quit, cx| cx.quit());

            shortcuts::bind_shortcuts(cx);
            // Editing keys local to text widgets, which the shortcut table does not cover.
            cx.bind_keys([
                KeyBinding::new("secondary-v", PickerPaste, Some("SearchPicker")),
                KeyBinding::new("secondary-a", EditorSelectAll, Some(CODE_EDITOR_CONTEXT)),
                KeyBinding::new("secondary-c", EditorCopy, Some(CODE_EDITOR_CONTEXT)),
                KeyBinding::new("secondary-x", EditorCut, Some(CODE_EDITOR_CONTEXT)),
                KeyBinding::new("secondary-v", EditorPaste, Some(CODE_EDITOR_CONTEXT)),
                KeyBinding::new("secondary-z", EditorUndo, Some(CODE_EDITOR_CONTEXT)),
                KeyBinding::new("secondary-shift-z", EditorRedo, Some(CODE_EDITOR_CONTEXT)),
            ]);

            cx.set_menus(vec![
                Menu::new("Strawberry").items([
                    MenuItem::action("Command Palette…", ToggleCommandPalette),
                    MenuItem::separator(),
                    MenuItem::action("Quit", Quit),
                ]),
                Menu::new("File").items([
                    MenuItem::action("Load Images…", OpenFile),
                    MenuItem::action("Save Image…", SaveImage),
                    MenuItem::separator(),
                    MenuItem::action("Open Pipeline…", OpenPipeline),
                    MenuItem::action("Save Pipeline…", SavePipeline),
                    MenuItem::separator(),
                    MenuItem::action("Load Annotations…", LoadAnnotations),
                    MenuItem::action("Save Annotations…", SaveAnnotations),
                ]),
            ]);

            let window_options = WindowOptions {
                window_min_size: Some(size(px(960.), px(540.))),
                titlebar: Some(TitlebarOptions {
                    title: Some(SharedString::from("Strawberry")),
                    appears_transparent: false,
                    ..Default::default()
                }),

                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    size: size(px(1280.), px(800.)),
                    origin: Point::new(px(200.), px(200.)),
                })),

                ..Default::default()
            };

            // Create a default 800x600 black image
            let width = 800u32;
            let height = 600u32;
            let mut data = RgbaImage::new(width, height);

            // Fill with black pixels (BGRA format for GPUI)
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel[0] = 0; // B
                pixel[1] = 0; // G
                pixel[2] = 0; // R
                pixel[3] = 255; // A
            }

            let frame = Frame::new(data);
            let img_frames = vec![frame];
            let img_data = Arc::new(RenderImage::new(img_frames));

            let main_window = cx.open_window(window_options, |window, cx| {
                let sidebar = cx.new(|cx| ToolSidebar::new(view_sender.clone(), window, cx));
                let hyperstack_bar = cx.new(HyperstackBar::new);
                let annotation_panel = cx.new(|cx| AnnotationPanel::new(view_sender.clone(), cx));
                let commands = commands::install(cx, &sidebar, view_sender.clone());
                let raw_primary_viewer = PrimaryViewer {
                    focus_handle: cx.focus_handle(),
                    zoom_level: 1.0,
                    original_width: 800,
                    original_height: 600,
                    pan_x: 0.0,
                    pan_y: 0.0,
                    pressed_keys: HashSet::new(),
                    command_receiver: view_recv.resubscribe(),
                    command_sender: view_sender.clone(),
                    output_frame_receiver: output_frames.clone(),
                    display_image: ImageSource::Render(img_data),
                    displayed_frame: Weak::new(),
                    output_is_current: false,
                    img_coords: Arc::new(RwLock::new(None)),
                    overlays: OverlayCollection::new(),
                    annotations: Arc::default(),
                    segmentation_labeling: false,
                    canvas_target: None,
                    canvas_gesture: None,
                    annotation_images: HashMap::new(),
                    snap_target: None,
                    toasts: vec![],
                    lost_channels_toast: None,
                    last_viewport_size: None,
                    pan_loop_running: false,
                    activity: None,
                    activity_epoch: 0,
                    busy_overlay: cx.new(|cx| BusyOverlay::new(false, cx)),
                    palette: None,
                    focus_before_palette: None,
                    commands,
                    sidebar: sidebar.clone(),
                    annotation_panel: annotation_panel.clone(),
                    importer: None,
                    hyperstack_bar: hyperstack_bar.clone(),
                    shape: Shape::default(),
                    layout: WorkspaceLayout::default(),
                };

                let viewer = cx.new(|cx| {
                    cx.subscribe(&annotation_panel, |_, _, _: &AnnotationPanelEvent, cx| {
                        cx.notify();
                    })
                    .detach();
                    cx.subscribe_in(
                        &sidebar,
                        window,
                        |viewer: &mut PrimaryViewer, _, _: &ToolSelected, window, cx| {
                            viewer.show_sidebar_tab(SidebarTab::Pipeline, window, cx);
                        },
                    )
                    .detach();
                    cx.observe_pending_input(window, |_, _, cx| cx.notify())
                        .detach();
                    cx.on_focus_lost(window, |viewer, window, cx| {
                        viewer.focus_handle.focus(window, cx);
                    })
                    .detach();
                    cx.on_blur(&raw_primary_viewer.focus_handle, window, |viewer, _, _| {
                        viewer.pressed_keys.clear();
                    })
                    .detach();
                    cx.subscribe(
                        &hyperstack_bar,
                        |viewer: &mut PrimaryViewer, _, event: &ViewSelected, _| {
                            let Some(load_generation) =
                                viewer.canvas_target.map(|target| target.load_generation)
                            else {
                                return;
                            };
                            if let Err(e) =
                                viewer.command_sender.send(PipelineCommand::SelectView {
                                    coordinates: event.0,
                                    load_generation,
                                })
                            {
                                eprintln!("Failed to select image: {e}");
                            }
                        },
                    )
                    .detach();
                    raw_primary_viewer.process_messages(window, cx);
                    raw_primary_viewer
                });

                // Focus the viewer so it can receive key events
                window.focus(&viewer.read(cx).focus_handle(cx), cx);

                viewer
            });

            let main_window = match main_window {
                Ok(window) => window,
                Err(e) => {
                    eprintln!("Failed to open main window: {e}");
                    return;
                }
            };

            cx.on_action(move |_: &ToggleCommandPalette, cx| {
                cx.defer(move |cx| {
                    if let Err(e) = main_window.update(cx, |viewer, window, cx| {
                        window.activate_window();
                        viewer.toggle_palette(window, cx);
                    }) {
                        eprintln!("Failed to toggle command palette: {e}");
                    }
                });
            });

            let main_window_id = main_window.window_id();
            cx.on_window_closed(move |cx, window_id| {
                if window_id == main_window_id {
                    cx.quit();
                }
            })
            .detach();

            // Activate the app after window creation
            cx.activate(true);
        });

    Ok(())
}
