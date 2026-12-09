use std::{collections::HashMap, ops::Range, sync::Arc};

use gpui::{
    App, ClickEvent, Context, CursorStyle, Div, ElementId, EventEmitter, FocusHandle, Focusable,
    FontWeight, IntoElement, KeyDownEvent, MouseButton, Render, Rgba, Role, ScrollHandle,
    ScrollStrategy, Stateful, Toggled, UniformListScrollHandle, Window, div, prelude::*, px,
    uniform_list,
};
use num_traits::ToPrimitive;
use rfd::AsyncFileDialog;
use strawberry_types::{
    AnnotationCommand, AnnotationDetails, AnnotationEdit, AnnotationLayerKey, AnnotationLayerKind,
    AnnotationLayerSummary, AnnotationLayerTarget, AnnotationSnapshot, CanvasTarget, CommandSender,
    CountData, CountTypeSummary, DraftResolution, ManualLayerTarget, PipelineCommand,
    PositionTraces, get_count_type_color,
};
use tokio::sync::oneshot;

use super::{
    Button, ButtonVariant,
    icon::Icon,
    prompts::{ask_trace_draft_resolution, confirm_delete_count_type, confirm_delete_layer},
    text_buffer::{InlineKeyOutcome, InlineTextBuffer},
    theme,
    tool_panel::{self, ListDirection},
    tooltip::TooltipView,
};
use crate::shortcuts::{AnnotationShortcut, TEXT_INPUT_CONTEXT, format_tooltip_with_shortcut};

const COUNT_ROW_HEIGHT: f32 = 36.0;
const MAX_VISIBLE_COUNT_ROWS: usize = 6;

/// Events emitted by `AnnotationPanel` when workspace chrome needs to respond.
pub enum AnnotationPanelEvent {
    DialogStateChanged,
    Reveal,
}

/// Displayed frame target, annotation snapshot, output currency, and labeling state kept in lockstep.
struct DisplayedAnnotations {
    target: CanvasTarget,
    snapshot: Arc<AnnotationSnapshot>,
    output_current: bool,
    segmentation_labeling: bool,
}

/// In-progress editing of a manual layer name.
struct RenameLayer {
    target: ManualLayerTarget,
    text: InlineTextBuffer,
}

/// Shared row parameters for rendering a virtualized count marker list.
#[derive(Clone, Copy)]
struct CountMarkerListContext {
    target: AnnotationLayerTarget,
    type_id: usize,
    dot_color: Rgba,
    editable: bool,
}

pub struct AnnotationPanel {
    sender: CommandSender,
    focus_handle: FocusHandle,
    frame: Option<DisplayedAnnotations>,
    show_markers: bool,
    layers_scroll: ScrollHandle,
    count_types_scroll: ScrollHandle,
    draft_segments_scroll: ScrollHandle,
    trace_paths_scroll: ScrollHandle,
    counts_scroll: UniformListScrollHandle,
    layer_focus: tool_panel::ListFocus<AnnotationLayerKey>,
    count_type_focus: tool_panel::ListFocus<usize>,
    rename: Option<RenameLayer>,
    rename_focus: FocusHandle,
    file_dialog_open: bool,
}

impl EventEmitter<AnnotationPanelEvent> for AnnotationPanel {}

impl Focusable for AnnotationPanel {
    /// Return the panel's root focus handle for keyboard shortcuts.
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl AnnotationPanel {
    /// Create a panel that follows the displayed image and its annotation snapshot.
    pub fn new(sender: CommandSender, cx: &Context<Self>) -> Self {
        Self {
            sender,
            focus_handle: cx.focus_handle(),
            frame: None,
            show_markers: false,
            layers_scroll: ScrollHandle::new(),
            count_types_scroll: ScrollHandle::new(),
            draft_segments_scroll: ScrollHandle::new(),
            trace_paths_scroll: ScrollHandle::new(),
            counts_scroll: UniformListScrollHandle::new(),
            layer_focus: tool_panel::ListFocus::new(),
            count_type_focus: tool_panel::ListFocus::new(),
            rename: None,
            rename_focus: cx.focus_handle(),
            file_dialog_open: false,
        }
    }

    /// Refresh layer controls and keep the reviewed count within the visible list.
    pub fn show(
        &mut self,
        target: CanvasTarget,
        snapshot: Arc<AnnotationSnapshot>,
        output_current: bool,
        segmentation_labeling: bool,
        cx: &mut Context<Self>,
    ) {
        let previous_generation = self.frame.as_ref().map(|frame| frame.target.load_generation);
        if previous_generation != Some(target.load_generation) {
            self.rename = None;
        }
        if let Some(rename) = &self.rename
            && !snapshot
                .layers
                .iter()
                .any(|layer| layer.target == AnnotationLayerTarget::Manual(rename.target))
        {
            self.rename = None;
        }
        let old_snapshot = self.frame.as_ref().map(|frame| &frame.snapshot);
        let old_review = old_snapshot.and_then(|previous| get_review_index(previous));
        let old_selected = old_snapshot.and_then(|previous| {
            previous
                .selected
                .as_ref()
                .map(|selected| selected.target)
        });
        let new_selected = snapshot.selected.as_ref().map(|selected| selected.target);
        if let Some(index) = get_review_index(&snapshot)
            && (old_review != Some(index) || old_selected != new_selected)
        {
            self.counts_scroll
                .scroll_to_item(index, ScrollStrategy::Nearest);
        }
        self.frame = Some(DisplayedAnnotations {
            target,
            snapshot,
            output_current,
            segmentation_labeling,
        });
        cx.notify();
    }

    /// Clear displayed annotation state when the active image collection is unloaded.
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.frame = None;
        self.rename = None;
        cx.notify();
    }

    /// Cancel any open inline rename, such as when leaving the Annotations tab.
    pub fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        if self.rename.take().is_some() {
            cx.notify();
        }
    }

    /// Return whether an annotation file can currently be loaded.
    #[must_use]
    pub const fn can_load(&self) -> bool {
        self.frame.is_some() && !self.file_dialog_open
    }

    /// Return whether the selected annotation layer can currently be saved.
    #[must_use]
    pub fn can_save(&self) -> bool {
        let Some(frame) = &self.frame else {
            return false;
        };
        !self.file_dialog_open
            && self.get_selected_layer().is_some_and(|layer| {
                frame.output_current || matches!(layer.target, AnnotationLayerTarget::Manual(_))
            })
    }

    /// Borrow the displayed snapshot when an image frame is loaded.
    fn get_snapshot(&self) -> Option<&AnnotationSnapshot> {
        self.frame.as_ref().map(|frame| frame.snapshot.as_ref())
    }

    /// Return whether the latest pipeline output is current.
    const fn is_output_current(&self) -> bool {
        match &self.frame {
            Some(frame) => frame.output_current,
            None => false,
        }
    }

    /// Find the current selection among the displayed layers.
    fn get_selected_layer(&self) -> Option<&AnnotationLayerSummary> {
        let snapshot = self.get_snapshot()?;
        let selected = snapshot.selected.as_ref()?.target;
        snapshot
            .layers
            .iter()
            .find(|layer| layer.target == selected)
    }

    /// Queue an operation against the displayed frame.
    fn send(&self, command: AnnotationCommand) {
        if let Some(frame) = &self.frame {
            send_annotation_command(&self.sender, frame.target, command);
        }
    }

    /// Update the file-dialog lock and notify the viewer so header buttons refresh.
    fn set_file_dialog_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.file_dialog_open != open {
            self.file_dialog_open = open;
            cx.emit(AnnotationPanelEvent::DialogStateChanged);
            cx.notify();
        }
    }

    /// Start editing the selected manual layer's name inline.
    fn begin_rename(
        &mut self,
        target: ManualLayerTarget,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.rename = Some(RenameLayer {
            target,
            text: InlineTextBuffer::new_selected(name.to_owned()),
        });
        self.rename_focus.focus(window, cx);
        cx.notify();
    }

    /// Return focus to the renamed layer row (or panel root) after ending inline editing.
    fn restore_layer_focus(
        &self,
        target: ManualLayerTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = AnnotationLayerKey::Manual(target.id);
        let keys: Vec<_> = self
            .get_snapshot()
            .map_or_default(|snapshot| {
                snapshot
                    .layers
                    .iter()
                    .map(|layer| layer.target.get_key())
                    .collect()
            });
        if keys.contains(&key) {
            self.layer_focus.focus(key, window, cx);
        } else {
            self.focus_handle.focus(window, cx);
        }
    }

    /// Cancel an active rename and return focus to the layer row.
    fn finish_cancel_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(edit) = self.rename.take() {
            self.restore_layer_focus(edit.target, window, cx);
            cx.notify();
        }
    }

    /// Submit a nonempty name to the layer the user started renaming.
    fn commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.rename.take() else {
            return;
        };
        let name = edit.text.get_text().trim();
        if name.is_empty() {
            self.rename = Some(edit);
            return;
        }
        self.send(AnnotationCommand::RenameLayer {
            target: edit.target,
            name: name.to_owned(),
        });
        self.restore_layer_focus(edit.target, window, cx);
        cx.notify();
    }

    /// Handle text editing keys while an inline layer rename field has focus.
    fn handle_rename_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
        let Some(rename) = &mut self.rename else {
            return;
        };
        match rename
            .text
            .apply_keystroke(&event.keystroke, clipboard.as_deref())
        {
            InlineKeyOutcome::Handled => {}
            InlineKeyOutcome::Submit => self.commit_rename(window, cx),
            InlineKeyOutcome::Cancel => self.finish_cancel_rename(window, cx),
            InlineKeyOutcome::Ignored => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Move layer selection with up and down arrow keys.
    fn navigate_layers(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rename.is_some() {
            return;
        }
        if let Some(direction) = ListDirection::from_key(event) {
            self.select_adjacent_layer(direction, window, cx);
            cx.stop_propagation();
        }
    }

    /// Execute an annotation shortcut, returning whether it was handled rather than propagated.
    pub fn handle_action(
        &mut self,
        action: AnnotationShortcut,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match action {
            AnnotationShortcut::NavigateCounts { forward } => {
                return self.send_from_snapshot(|snapshot| {
                    get_count_navigation_command(snapshot, forward)
                });
            }
            AnnotationShortcut::Save => self.open_save_dialog(window, cx),
            AnnotationShortcut::Load => self.open_load_dialog(window, cx),
            AnnotationShortcut::SelectAdjacentLayer(direction) => {
                if self.select_adjacent_layer(direction, window, cx) {
                    cx.emit(AnnotationPanelEvent::Reveal);
                }
            }
            AnnotationShortcut::ToggleLayerVisibility => {
                self.send_from_snapshot(get_toggle_layer_visibility_command);
            }
            AnnotationShortcut::RenameLayer => self.begin_rename_selected(window, cx),
            AnnotationShortcut::ConvertToManual => {
                let output_current = self.is_output_current();
                self.send_from_snapshot(|snapshot| {
                    get_convert_to_manual_command(snapshot, output_current)
                });
            }
            AnnotationShortcut::CreateLayer(kind) => {
                if self.frame.is_some() {
                    self.send(AnnotationCommand::CreateLayer(kind));
                    cx.emit(AnnotationPanelEvent::Reveal);
                }
            }
            AnnotationShortcut::DeleteLayer => self.confirm_delete_selected_layer(window, cx),
            AnnotationShortcut::SetMode(mode) => {
                if self
                    .frame
                    .as_ref()
                    .is_some_and(|frame| !frame.segmentation_labeling)
                {
                    self.send(AnnotationCommand::SetMode(Some(mode)));
                }
            }
            AnnotationShortcut::DeleteReviewedCount => {
                self.send_from_snapshot(get_delete_reviewed_count_command);
            }
            AnnotationShortcut::AddCountType => {
                self.send_from_snapshot(get_add_count_type_command);
            }
            AnnotationShortcut::SelectCountTypeAt(index) => {
                self.send_from_snapshot(|snapshot| get_select_count_type_command(snapshot, index));
            }
            AnnotationShortcut::CommitPath => {
                self.send_from_snapshot(get_commit_path_command);
            }
            AnnotationShortcut::DeleteLastDraftSegment => {
                self.send_from_snapshot(get_delete_last_draft_command);
            }
        }
        true
    }

    /// Select and focus the layer above or below the focused or selected one, wrapping at
    /// either end, returning whether a layer was selected.
    fn select_adjacent_layer(
        &mut self,
        direction: ListDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(snapshot) = self.get_snapshot() else {
            return false;
        };
        let keys: Vec<_> = snapshot
            .layers
            .iter()
            .map(|layer| layer.target.get_key())
            .collect();
        let current = self.layer_focus.focused_index(&keys, window).or_else(|| {
            snapshot.selected.as_ref().and_then(|selected| {
                keys.iter()
                    .position(|&key| key == selected.target.get_key())
            })
        });
        let Some(target) = tool_panel::next_list_index(current, keys.len(), direction) else {
            return false;
        };
        let Some(&key) = keys.get(target) else {
            return false;
        };
        self.rename = None;
        self.send(AnnotationCommand::SelectLayer(key));
        self.layer_focus.focus(key, window, cx);
        self.layers_scroll.scroll_to_item(target);
        cx.notify();
        true
    }

    /// Reveal the panel and start renaming the selected layer, if it is a manual layer.
    fn begin_rename_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(layer) = self.get_selected_layer() else {
            return;
        };
        if let Some(target) = layer.target.as_manual() {
            let name = layer.name.clone();
            cx.emit(AnnotationPanelEvent::Reveal);
            self.begin_rename(target, &name, window, cx);
        }
    }

    /// Delete the selected layer, if it is a manual layer, confirming first when it holds data.
    fn confirm_delete_selected_layer(&self, window: &Window, cx: &Context<Self>) {
        if let Some(layer) = self.get_selected_layer()
            && let Some(target) = layer.target.as_manual()
        {
            self.confirm_delete_layer(target, layer, window, cx);
        }
    }

    /// Queue the command built from the displayed snapshot, returning whether one applied.
    fn send_from_snapshot(
        &self,
        build: impl FnOnce(&AnnotationSnapshot) -> Option<AnnotationCommand>,
    ) -> bool {
        let Some(command) = self.get_snapshot().and_then(build) else {
            return false;
        };
        self.send(command);
        true
    }

    /// Move active count type selection with up and down arrow keys.
    fn navigate_count_types(
        &self,
        target: AnnotationLayerTarget,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(direction) = ListDirection::from_key(event) else {
            return;
        };
        let Some(AnnotationDetails::Counts {
            types, active_type, ..
        }) = self
            .get_snapshot()
            .and_then(|snapshot| snapshot.selected.as_ref())
            .map(|selected| &selected.details)
        else {
            return;
        };
        let ids: Vec<_> = types.iter().map(|kind| kind.id).collect();
        let current = self.count_type_focus.focused_index(&ids, window).or_else(|| {
            active_type.and_then(|active| ids.iter().position(|&id| id == active))
        });
        let Some(index) = tool_panel::next_list_index(current, ids.len(), direction) else {
            return;
        };
        let Some(&id) = ids.get(index) else {
            return;
        };
        self.send(AnnotationCommand::Edit {
            target,
            edit: AnnotationEdit::SelectCountType(id),
        });
        self.count_type_focus.focus(id, window, cx);
        self.count_types_scroll.scroll_to_item(index);
        cx.stop_propagation();
        cx.notify();
    }

    /// Confirm before deleting a manual layer that holds records or draft segments.
    fn confirm_delete_layer(
        &self,
        target: ManualLayerTarget,
        layer: &AnnotationLayerSummary,
        window: &Window,
        cx: &Context<Self>,
    ) {
        let command = AnnotationCommand::DeleteLayer { target };
        if !layer.has_records && !layer.has_drafts {
            self.send(command);
            return;
        }
        let Some(canvas) = self.frame.as_ref().map(|frame| frame.target) else {
            return;
        };
        let name = layer.name.clone();
        let sender = self.sender.clone();
        cx.spawn_in(window, async move |_, cx| {
            if confirm_delete_layer(cx, &name).await {
                send_annotation_command(&sender, canvas, command);
            }
        })
        .detach();
    }

    /// Confirm before deleting a count type when the layer holds markers across planes.
    fn confirm_delete_count_type(
        &self,
        target: AnnotationLayerTarget,
        type_id: usize,
        name: String,
        has_records: bool,
        window: &Window,
        cx: &Context<Self>,
    ) {
        let command = AnnotationCommand::Edit {
            target,
            edit: AnnotationEdit::DeleteCountType(type_id),
        };
        if !has_records {
            self.send(command);
            return;
        }
        let Some(canvas) = self.frame.as_ref().map(|frame| frame.target) else {
            return;
        };
        let sender = self.sender.clone();
        cx.spawn_in(window, async move |_, cx| {
            if confirm_delete_count_type(cx, &name).await {
                send_annotation_command(&sender, canvas, command);
            }
        })
        .detach();
    }

    /// Open a file chooser for either of the two annotation formats.
    pub fn open_load_dialog(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(target) = self
            .frame
            .as_ref()
            .filter(|_| !self.file_dialog_open)
            .map(|frame| frame.target)
        else {
            return;
        };
        self.set_file_dialog_open(true, cx);
        cx.spawn_in(window, async move |this, cx| {
            let file = AsyncFileDialog::new()
                .add_filter("Strawberry counts", &["sbcounts"])
                .add_filter("Strawberry traces", &["sbtraces"])
                .pick_file()
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.set_file_dialog_open(false, cx);
                if let Some(file) = file {
                    let path = file.path().to_path_buf();
                    send_annotation_command(
                        &panel.sender,
                        target,
                        AnnotationCommand::Load { path },
                    );
                }
            });
        })
        .detach();
    }

    /// Resolve drafts before opening the whole-layer save dialog.
    pub fn open_save_dialog(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.can_save() {
            return;
        }
        let Some(canvas) = self.frame.as_ref().map(|frame| frame.target) else {
            return;
        };
        let Some(layer) = self.get_selected_layer().cloned() else {
            return;
        };
        self.set_file_dialog_open(true, cx);
        let sender = self.sender.clone();
        cx.spawn_in(window, async move |this, cx| {
            let resolution = if layer.has_drafts {
                ask_trace_draft_resolution(cx).await
            } else {
                Some(DraftResolution::RequireResolved)
            };
            if let Some(drafts) = resolution {
                let extension = get_extension_for_kind(layer.kind);
                if let Some(file) = AsyncFileDialog::new()
                    .add_filter(get_kind_label(layer.kind), &[extension])
                    .set_file_name(match layer.kind {
                        AnnotationLayerKind::Counts => "counts.sbcounts",
                        AnnotationLayerKind::Traces => "traces.sbtraces",
                    })
                    .save_file()
                    .await
                {
                    let mut path = file.path().to_path_buf();
                    if path.extension().is_none() {
                        path.set_extension(extension);
                    }
                    send_annotation_command(
                        &sender,
                        canvas,
                        AnnotationCommand::Save {
                            target: layer.target,
                            path,
                            drafts,
                        },
                    );
                }
            }
            let _ = this.update(cx, |panel, cx| {
                panel.set_file_dialog_open(false, cx);
            });
        })
        .detach();
    }

    /// Render one manual or generated layer row, or its inline rename editor.
    fn render_layer_row(
        &self,
        layer: &AnnotationLayerSummary,
        selected_target: Option<AnnotationLayerTarget>,
        cx: &Context<Self>,
    ) -> Div {
        let key = layer.target.get_key();
        let selected = selected_target == Some(layer.target);
        let manual_target = layer.target.as_manual();
        let id = format_layer_id(key);
        let renaming = self
            .rename
            .as_ref()
            .filter(|edit| AnnotationLayerTarget::Manual(edit.target) == layer.target);

        let mut row = tool_panel::row()
            .id(ElementId::Name(format!("layer-row-{id}").into()))
            .w_full()
            .role(Role::RadioButton)
            .aria_toggled(if selected {
                Toggled::True
            } else {
                Toggled::False
            })
            .track_focus(&self.layer_focus.handle(key, cx))
            .cursor_pointer()
            .bg(if selected {
                theme::SURFACE_ALT
            } else {
                theme::SURFACE_DEEP
            })
            .hover(|style| style.bg(theme::SURFACE_ALT))
            .focus_visible(|style| style.bg(theme::SURFACE_ALT))
            .on_click(cx.listener(move |panel, _, window, cx| {
                cx.stop_propagation();
                if panel
                    .rename
                    .as_ref()
                    .is_some_and(|edit| AnnotationLayerKey::Manual(edit.target.id) == key)
                {
                    return;
                }
                panel.rename = None;
                panel.layer_focus.focus(key, window, cx);
                panel.send(AnnotationCommand::SelectLayer(key));
                cx.notify();
            }))
            .child(tool_panel::radio_indicator(selected, theme::ACCENT));

        if let Some(edit) = renaming {
            row = self
                .render_layer_rename_controls(row, edit, cx)
                .on_mouse_down_out(cx.listener(|panel, _, _, cx| {
                    panel.cancel_rename(cx);
                }));
        } else {
            row = Self::render_layer_display_controls(row, layer, &id, selected, manual_target, cx);
        }

        div().flex().flex_col().flex_none().min_w_0().child(row)
    }

    /// Populate a layer row with its kind icon, name, badge, visibility, and delete controls.
    fn render_layer_display_controls(
        row: Stateful<Div>,
        layer: &AnnotationLayerSummary,
        id: &str,
        selected: bool,
        manual_target: Option<ManualLayerTarget>,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let key = layer.target.get_key();
        let editable = manual_target.is_some();
        let layer_for_delete = layer.clone();
        let kind_icon = match layer.kind {
            AnnotationLayerKind::Counts => Icon::place_count(),
            AnnotationLayerKind::Traces => Icon::smart_trace(),
        }
        .size(14.)
        .color(if selected && layer.visible {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        });

        let mut name_el = div()
            .id(ElementId::Name(format!("layer-name-{id}").into()))
            .flex_1()
            .min_w_0()
            .px_1()
            .text_xs()
            .truncate()
            .font_weight(FontWeight::MEDIUM)
            .text_color(if layer.visible {
                theme::TEXT
            } else {
                theme::TEXT_MUTED
            })
            .child(layer.name.clone());

        if let Some(target) = manual_target {
            let name_for_rename = layer.name.clone();
            name_el = name_el
                .tooltip(|_, cx| {
                    cx.new(|_| TooltipView {
                        text: "Double-click to rename".to_owned(),
                    })
                    .into()
                })
                .on_click(cx.listener(move |panel, event: &ClickEvent, window, cx| {
                    if event.click_count() != 2 {
                        return;
                    }
                    cx.stop_propagation();
                    panel.begin_rename(target, &name_for_rename, window, cx);
                }));
        }

        let visibility_label = if layer.visible {
            "Hide layer"
        } else {
            "Show layer"
        };
        let eye_icon = if layer.visible {
            Icon::eye_open()
        } else {
            Icon::eye_closed().color(theme::TEXT_MUTED)
        };

        row.child(div().flex_none().pl_1().child(kind_icon))
            .child(name_el)
            .when(!editable, |row| {
                row.child(
                    div()
                        .flex_none()
                        .h(px(20.))
                        .flex()
                        .items_center()
                        .px(px(6.))
                        .rounded_sm()
                        .bg(theme::SURFACE_DEEP)
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::TEXT_MUTED)
                        .child("Auto"),
                )
            })
            .child(
                Button::new(ElementId::Name(format!("show-{id}").into()))
                    .variant(ButtonVariant::Ghost)
                    .icon(eye_icon, visibility_label)
                    .tooltip_text(visibility_label)
                    .on_click(cx.listener(move |panel, _, _, _| {
                        panel.send(AnnotationCommand::ToggleVisibility(key));
                    })),
            )
            .when_some(manual_target, |row, target| {
                row.child(
                    Button::new(ElementId::Name(format!("delete-{id}").into()))
                        .variant(ButtonVariant::Delete)
                        .tooltip_text("Delete layer")
                        .aria_label("Delete layer")
                        .on_click(cx.listener(move |panel, _, window, cx| {
                            panel.confirm_delete_layer(target, &layer_for_delete, window, cx);
                        })),
                )
            })
            .when(!editable, |row| row.child(div().flex_none().w(px(20.))))
    }

    /// Populate a layer row with the inline name editor and save/cancel controls.
    fn render_layer_rename_controls(
        &self,
        row: Stateful<Div>,
        edit: &RenameLayer,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let parts = edit.text.split_for_display();
        row.child(
            div()
                .id("annotation-layer-name")
                .key_context(TEXT_INPUT_CONTEXT)
                .track_focus(&self.rename_focus)
                .flex()
                .items_center()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .h(px(26.))
                .px_2()
                .rounded_sm()
                .border_1()
                .border_color(theme::BORDER)
                .focus(|style| style.border_color(theme::ACCENT))
                .bg(theme::SURFACE_DEEP)
                .cursor(CursorStyle::IBeam)
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .on_key_down(cx.listener(Self::handle_rename_key))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|panel, _, window, cx| {
                        panel.rename_focus.focus(window, cx);
                        cx.stop_propagation();
                    }),
                )
                .child(
                    div()
                        .flex_none()
                        .when(parts.all_selected, |el| el.bg(theme::ACCENT))
                        .child(parts.before.to_owned()),
                )
                .when(!parts.all_selected, |el| {
                    el.child(div().flex_none().w(px(1.)).h(px(14.)).bg(theme::TEXT))
                })
                .child(div().flex_none().child(parts.after.to_owned())),
        )
        .child(
            Button::new("save-annotation-name")
                .compact()
                .label("Save")
                .disabled(edit.text.get_text().trim().is_empty())
                .on_click(cx.listener(|panel, _, window, cx| panel.commit_rename(window, cx))),
        )
        .child(
            Button::new("cancel-annotation-rename")
                .variant(ButtonVariant::Ghost)
                .icon(Icon::x(), "Cancel rename")
                .tooltip_text("Cancel rename")
                .on_click(cx.listener(|panel, _, window, cx| {
                    panel.finish_cancel_rename(window, cx);
                })),
        )
    }

    /// Build the list and creation controls for the displayed grid's layers.
    fn render_layers(&self, cx: &Context<Self>) -> Div {
        let layers = self
            .get_snapshot()
            .map_or(&[][..], |snapshot| snapshot.layers.as_slice());
        let selected_target = self
            .get_snapshot()
            .and_then(|snapshot| snapshot.selected.as_ref())
            .map(|selected| selected.target);
        let keys: Vec<_> = layers.iter().map(|layer| layer.target.get_key()).collect();
        self.layer_focus.sync(&keys, cx);

        let list = tool_panel::list("annotation-layers", &self.layers_scroll)
            .role(Role::RadioGroup)
            .on_key_down(cx.listener(Self::navigate_layers))
            .when(layers.is_empty(), |el| {
                el.child(tool_panel::empty("No annotation layers"))
            })
            .children(
                layers
                    .iter()
                    .map(|layer| self.render_layer_row(layer, selected_target, cx)),
            );

        let create_buttons = tool_panel::file_actions().children(
            [
                (
                    AnnotationLayerKind::Counts,
                    "create-count-layer",
                    "Count layer",
                ),
                (
                    AnnotationLayerKind::Traces,
                    "create-trace-layer",
                    "Trace layer",
                ),
            ]
            .map(|(kind, id, label)| {
                Button::new(id)
                    .compact()
                    .flex_1()
                    .min_w_0()
                    .child(Icon::plus())
                    .label(label)
                    .disabled(self.frame.is_none())
                    .on_click(cx.listener(move |panel, _, _, _| {
                        panel.send(AnnotationCommand::CreateLayer(kind));
                    }))
            }),
        );

        let can_convert = selected_target
            .and_then(AnnotationLayerTarget::as_generated)
            .is_some();

        tool_panel::section("Layers")
            .child(list)
            .child(create_buttons)
            .when(can_convert, |section| {
                section.child(
                    Button::new("convert-annotation-layer")
                        .compact()
                        .w_full()
                        .label("Convert to manual")
                        .disabled(!self.is_output_current())
                        .on_click(cx.listener(|panel, _, _, _| {
                            let output_current = panel.is_output_current();
                            panel.send_from_snapshot(|snapshot| {
                                get_convert_to_manual_command(snapshot, output_current)
                            });
                        })),
                )
            })
    }

    /// Build the count layer section: count types and marker review list.
    fn render_counts_section(
        &self,
        layer: &AnnotationLayerSummary,
        types: &[CountTypeSummary],
        active_type: Option<usize>,
        counts: &HashMap<usize, Vec<CountData>>,
        review_index: Option<usize>,
        cx: &Context<Self>,
    ) -> Div {
        let marker_count = active_type
            .and_then(|id| counts.get(&id))
            .map_or(0, Vec::len);

        tool_panel::section("Count types")
            .child(self.render_count_types(layer, types, active_type, counts, cx))
            .child(div().h(px(1.)).bg(theme::BORDER_MUTED))
            .child(self.render_count_markers(
                layer.target,
                active_type,
                marker_count,
                review_index,
                cx,
            ))
    }

    /// Build the bordered count types list and its add-type action.
    fn render_count_types(
        &self,
        layer: &AnnotationLayerSummary,
        types: &[CountTypeSummary],
        active_type: Option<usize>,
        counts: &HashMap<usize, Vec<CountData>>,
        cx: &Context<Self>,
    ) -> Div {
        let target = layer.target;
        let editable = matches!(target, AnnotationLayerTarget::Manual(_));
        let ids: Vec<_> = types.iter().map(|kind| kind.id).collect();
        self.count_type_focus.sync(&ids, cx);

        let list = tool_panel::list("annotation-count-types", &self.count_types_scroll)
            .role(Role::RadioGroup)
            .on_key_down(cx.listener(move |panel, event, window, cx| {
                panel.navigate_count_types(target, event, window, cx);
            }))
            .when(types.is_empty(), |el| {
                el.child(tool_panel::empty("No count types"))
            })
            .children(types.iter().map(|kind| {
                let count = counts.get(&kind.id).map_or(0, Vec::len);
                let selected = active_type == Some(kind.id);
                self.render_count_type_row(layer, kind, count, selected, editable, cx)
            }));

        div()
            .flex()
            .flex_col()
            .gap_2()
            .min_w_0()
            .child(list)
            .when(editable, |el| {
                el.child(
                    Button::new("add-count-type")
                        .compact()
                        .w_full()
                        .child(Icon::plus())
                        .label("Add type")
                        .on_click(cx.listener(|panel, _, _, _| {
                            panel.send_from_snapshot(get_add_count_type_command);
                        })),
                )
            })
    }

    /// Render one selectable count type row with color indicator, count, and visibility.
    fn render_count_type_row(
        &self,
        layer: &AnnotationLayerSummary,
        kind: &CountTypeSummary,
        count: usize,
        selected: bool,
        editable: bool,
        cx: &Context<Self>,
    ) -> Div {
        let target = layer.target;
        let id = kind.id;
        let color: Rgba = get_count_type_color(id).into();

        div().flex().flex_col().flex_none().min_w_0().child(
            tool_panel::row()
                .id(("count-type-row", id))
                .w_full()
                .role(Role::RadioButton)
                .aria_toggled(if selected {
                    Toggled::True
                } else {
                    Toggled::False
                })
                .track_focus(&self.count_type_focus.handle(id, cx))
                .cursor_pointer()
                .bg(if selected {
                    theme::SURFACE_ALT
                } else {
                    theme::SURFACE_DEEP
                })
                .hover(|style| style.bg(theme::SURFACE_ALT))
                .focus_visible(|style| style.bg(theme::SURFACE_ALT))
                .on_click(cx.listener(move |panel, _, window, cx| {
                    cx.stop_propagation();
                    panel.count_type_focus.focus(id, window, cx);
                    panel.send(AnnotationCommand::Edit {
                        target,
                        edit: AnnotationEdit::SelectCountType(id),
                    });
                }))
                .child(tool_panel::radio_indicator(selected, color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px_2()
                        .text_xs()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if kind.visible {
                            theme::TEXT
                        } else {
                            theme::TEXT_MUTED
                        })
                        .child(kind.name.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .min_w(px(24.))
                        .text_right()
                        .text_xs()
                        .text_color(if selected {
                            theme::TEXT
                        } else {
                            theme::TEXT_MUTED
                        })
                        .child(count.to_string()),
                )
                .when(editable, |row| {
                    Self::append_count_type_actions(row, layer, kind, cx)
                }),
        )
    }

    /// Append visibility and deletion buttons to an editable count type row.
    fn append_count_type_actions(
        row: Stateful<Div>,
        layer: &AnnotationLayerSummary,
        kind: &CountTypeSummary,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let target = layer.target;
        let has_records = layer.has_records;
        let id = kind.id;
        let delete_name = kind.name.clone();
        let visibility_label = if kind.visible {
            "Hide count type"
        } else {
            "Show count type"
        };
        let eye_icon = if kind.visible {
            Icon::eye_open()
        } else {
            Icon::eye_closed().color(theme::TEXT_MUTED)
        };
        row.child(
            Button::new(("show-count-type", id))
                .variant(ButtonVariant::Ghost)
                .icon(eye_icon, visibility_label)
                .tooltip_text(visibility_label)
                .on_click(cx.listener(move |panel, _, _, _| {
                    panel.send(AnnotationCommand::Edit {
                        target,
                        edit: AnnotationEdit::ToggleCountTypeVisibility(id),
                    });
                })),
        )
        .child(
            Button::new(("delete-count-type", id))
                .variant(ButtonVariant::Delete)
                .tooltip_text("Delete count type")
                .aria_label("Delete count type")
                .on_click(cx.listener(move |panel, _, window, cx| {
                    panel.confirm_delete_count_type(
                        target,
                        id,
                        delete_name.clone(),
                        has_records,
                        window,
                        cx,
                    );
                })),
        )
    }

    /// Show the collapsible virtualized marker list and Previous/Next review controls.
    fn render_count_markers(
        &self,
        target: AnnotationLayerTarget,
        active_type: Option<usize>,
        marker_count: usize,
        review_index: Option<usize>,
        cx: &Context<Self>,
    ) -> Div {
        let label = match review_index {
            Some(index) if marker_count > 0 => {
                format!("Markers ({} / {marker_count})", index.saturating_add(1))
            }
            _ => format!("Markers ({marker_count})"),
        };

        let header = div()
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            .child(
                Button::new("annotation-markers-disclosure")
                    .variant(ButtonVariant::Ghost)
                    .compact()
                    .flex_1()
                    .min_w_0()
                    .justify_start()
                    .px_0()
                    .aria_expanded(self.show_markers)
                    .child(Icon::disclosure(self.show_markers))
                    .label(label)
                    .on_click(cx.listener(|panel, _, _, cx| {
                        panel.show_markers = !panel.show_markers;
                        cx.notify();
                    })),
            )
            .children(
                [
                    (false, "prev-count", "Prev", "Previous count"),
                    (true, "next-count", "Next", "Next count"),
                ]
                .map(|(forward, id, text, tooltip)| {
                    Button::new(id)
                        .variant(ButtonVariant::Ghost)
                        .compact()
                        .label(text)
                        .tooltip_text(format_tooltip_with_shortcut(
                            tooltip,
                            AnnotationShortcut::NavigateCounts { forward },
                        ))
                        .disabled(marker_count == 0)
                        .on_click(cx.listener(move |panel, _, _, _| {
                            panel.send_from_snapshot(|snapshot| {
                                get_count_navigation_command(snapshot, forward)
                            });
                        }))
                }),
            );

        let container = div().flex().flex_col().gap_2().min_w_0().child(header);
        if !self.show_markers {
            return container;
        }
        container.child(self.render_count_markers_list(target, active_type, marker_count, cx))
    }

    /// Build the bordered virtualized list of markers for the active count type.
    fn render_count_markers_list(
        &self,
        target: AnnotationLayerTarget,
        active_type: Option<usize>,
        marker_count: usize,
        cx: &Context<Self>,
    ) -> Div {
        let box_el = || {
            div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .border_1()
                .border_color(theme::BORDER)
                .rounded_md()
                .bg(theme::SURFACE_DEEP)
        };
        let Some(type_id) = active_type.filter(|_| marker_count > 0) else {
            return box_el().child(tool_panel::empty("No counts on this plane"));
        };

        let list_context = CountMarkerListContext {
            target,
            type_id,
            dot_color: get_count_type_color(type_id).into(),
            editable: matches!(target, AnnotationLayerTarget::Manual(_)),
        };
        let visible_rows = marker_count
            .min(MAX_VISIBLE_COUNT_ROWS)
            .to_f32()
            .unwrap_or(0.0);
        let list_height = visible_rows * COUNT_ROW_HEIGHT;

        box_el()
            .on_scroll_wheel(move |_, _, cx| {
                if marker_count > MAX_VISIBLE_COUNT_ROWS {
                    cx.stop_propagation();
                }
            })
            .child(
                uniform_list(
                    "annotation-count-records",
                    marker_count,
                    cx.processor(move |panel, range: Range<usize>, _, cx| {
                        let Some(AnnotationDetails::Counts {
                            counts,
                            review_index,
                            ..
                        }) = panel
                            .get_snapshot()
                            .and_then(|snapshot| snapshot.selected.as_ref())
                            .map(|selected| &selected.details)
                        else {
                            return Vec::new();
                        };
                        let Some(markers) = counts.get(&list_context.type_id) else {
                            return Vec::new();
                        };
                        range
                            .filter_map(|index| {
                                let marker = markers.get(index)?;
                                Some(Self::render_count_marker_row(
                                    list_context,
                                    index,
                                    marker,
                                    *review_index == Some(index),
                                    cx,
                                ))
                            })
                            .collect()
                    }),
                )
                .track_scroll(&self.counts_scroll)
                .w_full()
                .min_w_0()
                .h(px(list_height)),
            )
    }

    /// Render one count marker row with index, coordinates, and optional delete button.
    fn render_count_marker_row(
        list: CountMarkerListContext,
        index: usize,
        marker: &CountData,
        selected: bool,
        cx: &Context<Self>,
    ) -> Div {
        let (x, y) = marker.position;
        div().w_full().h(px(COUNT_ROW_HEIGHT)).child(
            tool_panel::row()
                .id(("review-count", index))
                .w_full()
                .h(px(COUNT_ROW_HEIGHT))
                .cursor_pointer()
                .bg(if selected {
                    theme::SURFACE_ALT
                } else {
                    theme::SURFACE_DEEP
                })
                .hover(|style| style.bg(theme::SURFACE_ALT))
                .on_click(cx.listener(move |panel, _, window, cx| {
                    cx.stop_propagation();
                    panel.focus_handle.focus(window, cx);
                    panel.send(AnnotationCommand::Edit {
                        target: list.target,
                        edit: AnnotationEdit::ReviewCount {
                            type_id: list.type_id,
                            index,
                        },
                    });
                }))
                .child(
                    div()
                        .flex_none()
                        .size(px(6.))
                        .rounded_full()
                        .bg(list.dot_color),
                )
                .child(
                    div()
                        .flex_none()
                        .min_w(px(28.))
                        .pr_1()
                        .text_right()
                        .text_xs()
                        .text_color(theme::TEXT_MUTED)
                        .child(format!("#{}", index.saturating_add(1))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .child(format!("({x}, {y})")),
                )
                .when(list.editable, |row| {
                    row.child(
                        Button::new(("delete-count", index))
                            .variant(ButtonVariant::Delete)
                            .tooltip_text("Delete count")
                            .aria_label("Delete count")
                            .on_click(cx.listener(move |panel, _, _, _| {
                                panel.send(AnnotationCommand::Edit {
                                    target: list.target,
                                    edit: AnnotationEdit::DeleteCount {
                                        type_id: list.type_id,
                                        index,
                                    },
                                });
                            })),
                    )
                }),
        )
    }

    /// Build the draft-segments section for a manual trace layer.
    fn render_draft_segments_section(
        &self,
        target: AnnotationLayerTarget,
        traces: &PositionTraces,
        cx: &Context<Self>,
    ) -> Div {
        let list = tool_panel::list("annotation-draft-segments", &self.draft_segments_scroll)
            .when(traces.current_path_segments.is_empty(), |el| {
                el.child(tool_panel::empty("No segments"))
            })
            .children(
                traces
                    .current_path_segments
                    .iter()
                    .enumerate()
                    .map(|(segment, _)| {
                        render_trace_segment_row(
                            ElementId::Name(format!("delete-draft-segment-{segment}").into()),
                            format!("Segment {}", segment.saturating_add(1)),
                            Some(AnnotationEdit::DeleteDraft(segment)),
                            target,
                            false,
                            cx,
                        )
                    }),
            );

        tool_panel::section("Current path").child(list).child(
            Button::new("commit-trace-path")
                .variant(ButtonVariant::Success)
                .large()
                .w_full()
                .label("Commit path")
                .disabled(traces.current_path_segments.is_empty())
                .tooltip_text(format_tooltip_with_shortcut(
                    "Commit segments to a path",
                    AnnotationShortcut::CommitPath,
                ))
                .on_click(cx.listener(|panel, _, _, _| {
                    panel.send_from_snapshot(get_commit_path_command);
                })),
        )
    }

    /// Build the committed paths and nested segments section for a trace layer.
    fn render_committed_paths_section(
        &self,
        target: AnnotationLayerTarget,
        traces: &PositionTraces,
        editable: bool,
        cx: &Context<Self>,
    ) -> Div {
        let mut list = tool_panel::list("annotation-trace-paths", &self.trace_paths_scroll);
        if traces.paths.is_empty() {
            list = list.child(tool_panel::empty("No paths on this plane"));
        }
        for (path, segments) in traces.paths.iter().enumerate() {
            let segment_summary = if segments.len() == 1 {
                "1 segment".to_owned()
            } else {
                format!("{} segments", segments.len())
            };
            list = list.child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(theme::BORDER_MUTED)
                    .bg(theme::SURFACE_ALT)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(format!("Path {}", path.saturating_add(1))),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(theme::TEXT_MUTED)
                            .child(segment_summary),
                    )
                    .when(editable, |row| {
                        row.child(
                            Button::new(("delete-trace-path", path))
                                .variant(ButtonVariant::Delete)
                                .tooltip_text("Delete path")
                                .aria_label("Delete path")
                                .on_click(cx.listener(move |panel, _, _, _| {
                                    panel.send(AnnotationCommand::Edit {
                                        target,
                                        edit: AnnotationEdit::DeletePath(path),
                                    });
                                })),
                        )
                    }),
            );
            for segment in 0..segments.len() {
                list = list.child(render_trace_segment_row(
                    ElementId::Name(format!("delete-path-{path}-segment-{segment}").into()),
                    format!("Segment {}", segment.saturating_add(1)),
                    editable.then_some(AnnotationEdit::DeleteSegment { path, segment }),
                    target,
                    true,
                    cx,
                ));
            }
        }
        tool_panel::section("Paths").child(list)
    }
}

impl Render for AnnotationPanel {
    /// Present the layer list and current-plane count or trace controls.
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut content = tool_panel::panel().child(self.render_layers(cx));

        if let Some(snapshot) = self.get_snapshot()
            && let Some(selected) = &snapshot.selected
            && let Some(layer) = snapshot
                .layers
                .iter()
                .find(|layer| layer.target == selected.target)
        {
            match &selected.details {
                AnnotationDetails::Counts {
                    types,
                    active_type,
                    counts,
                    review_index,
                } => {
                    content = content.child(self.render_counts_section(
                        layer,
                        types,
                        *active_type,
                        counts,
                        *review_index,
                        cx,
                    ));
                }
                AnnotationDetails::Traces(traces) => {
                    let editable = matches!(layer.target, AnnotationLayerTarget::Manual(_));
                    if editable {
                        content = content.child(self.render_draft_segments_section(
                            layer.target,
                            traces,
                            cx,
                        ));
                    }
                    content = content.child(self.render_committed_paths_section(
                        layer.target,
                        traces,
                        editable,
                        cx,
                    ));
                }
            }
        }

        div()
            .id("annotations-panel")
            .track_focus(&self.focus_handle)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|panel, _, window, cx| {
                    if !window.default_prevented() {
                        panel.focus_handle.focus(window, cx);
                    }
                }),
            )
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::WINDOW_BG)
            .child(
                div()
                    .id("annotation-panel-content")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(content),
            )
    }
}

/// Return the selected layer's target and details.
fn get_selected_details(
    snapshot: &AnnotationSnapshot,
) -> Option<(AnnotationLayerTarget, &AnnotationDetails)> {
    let selected = snapshot.selected.as_ref()?;
    Some((selected.target, &selected.details))
}

/// Return the selected manual trace layer's target and traces on the displayed plane.
fn get_selected_manual_traces(
    snapshot: &AnnotationSnapshot,
) -> Option<(AnnotationLayerTarget, &PositionTraces)> {
    match get_selected_details(snapshot)? {
        (target @ AnnotationLayerTarget::Manual(_), AnnotationDetails::Traces(traces)) => {
            Some((target, traces))
        }
        _ => None,
    }
}

/// Build the command that reviews the next or previous count of the active type, if it has any
/// on the displayed plane.
fn get_count_navigation_command(
    snapshot: &AnnotationSnapshot,
    forward: bool,
) -> Option<AnnotationCommand> {
    let (
        target,
        AnnotationDetails::Counts {
            active_type,
            counts,
            ..
        },
    ) = get_selected_details(snapshot)?
    else {
        return None;
    };
    if counts.get(active_type.as_ref()?).is_none_or(Vec::is_empty) {
        return None;
    }
    Some(AnnotationCommand::Edit {
        target,
        edit: AnnotationEdit::NavigateCounts { forward },
    })
}

/// Build the command that deletes the reviewed count, if the selected layer is manual.
fn get_delete_reviewed_count_command(snapshot: &AnnotationSnapshot) -> Option<AnnotationCommand> {
    let (target @ AnnotationLayerTarget::Manual(_), AnnotationDetails::Counts { active_type, .. }) =
        get_selected_details(snapshot)?
    else {
        return None;
    };
    Some(AnnotationCommand::Edit {
        target,
        edit: AnnotationEdit::DeleteCount {
            type_id: (*active_type)?,
            index: get_review_index(snapshot)?,
        },
    })
}

/// Build the command that adds a count type, if the selected layer is a manual count layer.
fn get_add_count_type_command(snapshot: &AnnotationSnapshot) -> Option<AnnotationCommand> {
    match get_selected_details(snapshot)? {
        (target @ AnnotationLayerTarget::Manual(_), AnnotationDetails::Counts { .. }) => {
            Some(AnnotationCommand::Edit {
                target,
                edit: AnnotationEdit::AddCountType,
            })
        }
        _ => None,
    }
}

/// Build the command that makes the count type at `index` active in the selected count layer.
fn get_select_count_type_command(
    snapshot: &AnnotationSnapshot,
    index: usize,
) -> Option<AnnotationCommand> {
    let (target, AnnotationDetails::Counts { types, .. }) = get_selected_details(snapshot)? else {
        return None;
    };
    Some(AnnotationCommand::Edit {
        target,
        edit: AnnotationEdit::SelectCountType(types.get(index)?.id),
    })
}

/// Build the command that commits the draft segments of the selected manual trace layer.
fn get_commit_path_command(snapshot: &AnnotationSnapshot) -> Option<AnnotationCommand> {
    let (target, traces) = get_selected_manual_traces(snapshot)?;
    (!traces.current_path_segments.is_empty()).then_some(AnnotationCommand::Edit {
        target,
        edit: AnnotationEdit::CommitPath,
    })
}

/// Build the command that deletes the last draft segment of the selected manual trace layer.
fn get_delete_last_draft_command(snapshot: &AnnotationSnapshot) -> Option<AnnotationCommand> {
    let (target, traces) = get_selected_manual_traces(snapshot)?;
    let last = traces.current_path_segments.len().checked_sub(1)?;
    Some(AnnotationCommand::Edit {
        target,
        edit: AnnotationEdit::DeleteDraft(last),
    })
}

/// Build the command that shows or hides the selected layer.
fn get_toggle_layer_visibility_command(snapshot: &AnnotationSnapshot) -> Option<AnnotationCommand> {
    let selected = snapshot.selected.as_ref()?;
    Some(AnnotationCommand::ToggleVisibility(
        selected.target.get_key(),
    ))
}

/// Build the command that copies the selected generated layer into a manual layer, which needs
/// current pipeline output.
fn get_convert_to_manual_command(
    snapshot: &AnnotationSnapshot,
    output_current: bool,
) -> Option<AnnotationCommand> {
    let target = snapshot.selected.as_ref()?.target.as_generated()?;
    output_current.then_some(AnnotationCommand::ConvertToManual(target))
}

/// Queue an annotation command with the frame captured before any file or confirmation dialog.
pub fn send_annotation_command(
    sender: &CommandSender,
    target: CanvasTarget,
    command: AnnotationCommand,
) {
    let _ = sender.send(PipelineCommand::Annotations {
        target,
        command,
        reply: oneshot::channel().0,
    });
}

/// Return the reviewed row index for a count layer.
const fn get_review_index(snapshot: &AnnotationSnapshot) -> Option<usize> {
    match &snapshot.selected {
        Some(selected) => match &selected.details {
            AnnotationDetails::Counts { review_index, .. } => *review_index,
            AnnotationDetails::Traces(_) => None,
        },
        None => None,
    }
}

/// Build a stable string identifier for a manual or generated layer key.
fn format_layer_id(key: AnnotationLayerKey) -> String {
    match key {
        AnnotationLayerKey::Manual(id) => format!("manual-{}", id.0),
        AnnotationLayerKey::Generated(id) => {
            format!(
                "generated-{}-{}",
                id.producer.0,
                get_extension_for_kind(id.kind)
            )
        }
    }
}

/// Build a trace segment row with optional indentation and deletion button.
fn render_trace_segment_row(
    delete_id: ElementId,
    label: String,
    edit: Option<AnnotationEdit>,
    target: AnnotationLayerTarget,
    indented: bool,
    cx: &Context<AnnotationPanel>,
) -> Div {
    tool_panel::row()
        .when(indented, Styled::pl_4)
        .child(div().flex_1().min_w_0().text_xs().child(label))
        .when_some(edit, |el, edit| {
            el.child(
                Button::new(delete_id)
                    .variant(ButtonVariant::Delete)
                    .tooltip_text("Delete segment")
                    .aria_label("Delete segment")
                    .on_click(cx.listener(move |panel, _, _, _| {
                        panel.send(AnnotationCommand::Edit {
                            target,
                            edit: edit.clone(),
                        });
                    })),
            )
        })
}

/// Return the filename extension for an annotation layer kind.
const fn get_extension_for_kind(kind: AnnotationLayerKind) -> &'static str {
    match kind {
        AnnotationLayerKind::Counts => "sbcounts",
        AnnotationLayerKind::Traces => "sbtraces",
    }
}

/// Return the display name for an annotation layer kind.
const fn get_kind_label(kind: AnnotationLayerKind) -> &'static str {
    match kind {
        AnnotationLayerKind::Counts => "Counts",
        AnnotationLayerKind::Traces => "Traces",
    }
}
