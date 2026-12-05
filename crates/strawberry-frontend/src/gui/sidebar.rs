use std::{collections::HashMap, rc::Rc};

use gpui::{
    AnyElement, AnyView, App, Bounds, Context, Div, DragMoveEvent, EventEmitter, FocusHandle,
    Focusable, FontWeight, KeyBinding, MouseButton, Pixels, Point, Render, ScrollHandle, Window,
    div, prelude::*, px,
};
use rfd::FileDialog;
use strawberry_types::{
    AnnotationLayerId, AnnotationLayerKind, BackendToolType, ChannelSelection, ChannelSet,
    CommandSender, PipelineCommand, PipelineState, ToolChannels, ToolId, ToolSummary,
    describe_channel, describe_lost_channels, get_tool_instance_labels,
};

use super::{
    Button, ButtonVariant, ToggleButton,
    actions::actions,
    busy::BusyOverlay,
    icon::Icon,
    theme, tool_panel,
    tool_picker::{ToolChoice, ToolPicker, ToolPickerEvent},
    tooltip::TooltipView,
};

pub type PanelFactory = Rc<dyn Fn(ToolId, &mut Window, &mut App) -> ToolPanel>;
const SLOT_HEIGHT: f32 = 8.0;
const KEY_CONTEXT: &str = "ToolSidebar";
/// Wide enough for a two-digit channel label, so toggles line up in columns as they wrap.
const CHANNEL_TOGGLE_WIDTH: f32 = 44.0;

actions!([ToggleSelectedToolEnabled]);

pub struct ToolPanel {
    pub view: AnyView,
    pub focus: FocusHandle,
}

/// This struct tracks tool registrations for both the command pallete and the sidebar.
pub struct ToolRegistration {
    kind: BackendToolType,
    /// Builds the tool's own controls; `None` for tools whose card holds only the shared ones.
    factory: Option<PanelFactory>,
}

impl ToolRegistration {
    /// Create `ToolRegistration` with its initial state and configuration.
    pub const fn new(kind: BackendToolType, factory: Option<PanelFactory>) -> Self {
        Self { kind, factory }
    }
}

#[derive(Default)]
struct InstancePanel {
    panel: Option<ToolPanel>,
    expanded: bool,
    channels_open: bool,
}

#[derive(Clone)]
struct DraggedTool {
    id: ToolId,
    label: String,
    width: Pixels,
}

struct ToolDragPreview(DraggedTool);

impl Render for ToolDragPreview {
    /// Build the sidebar view
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w(self.0.width)
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(theme::ACCENT)
            .bg(theme::CONTROL)
            .text_color(theme::TEXT)
            .text_sm()
            .shadow_lg()
            .child(self.0.label.clone())
    }
}

pub struct ToolSelected;

pub struct ToolSidebar {
    tools: Vec<ToolRegistration>,
    instances: HashMap<ToolId, InstancePanel>,
    state: PipelineState,
    sender: CommandSender,
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
    focus_requested: Option<ToolId>,
    add_menu: Option<gpui::Entity<ToolPicker>>,
    annotation_picker: Option<AnnotationLayerKind>,
    drag_tool: Option<ToolId>,
    drop_slot: Option<usize>,
    busy_overlay: gpui::Entity<BusyOverlay>,
}

impl EventEmitter<ToolSelected> for ToolSidebar {}

impl ToolSidebar {
    /// Create `ToolSidebar` with its initial state and configuration.
    pub fn new(sender: CommandSender, window: &Window, cx: &mut Context<Self>) -> Self {
        let (reply, subscription) = tokio::sync::oneshot::channel();
        let _ = sender.send(PipelineCommand::SubscribePipeline(reply));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(mut receiver) = subscription.await else {
                return;
            };
            loop {
                let state = receiver.borrow_and_update().clone();
                if this
                    .update(cx, |this, cx| {
                        this.instances
                            .retain(|id, _| state.tools.iter().any(|tool| tool.id == *id));
                        if let Some(id) = state.selected_tool
                            && !this.instances.contains_key(&id)
                        {
                            this.instances.insert(
                                id,
                                InstancePanel {
                                    expanded: true,
                                    ..InstancePanel::default()
                                },
                            );
                            this.focus_requested = Some(id);
                        }
                        if let Some(kind) = this.annotation_picker {
                            let exports = &state.annotation_exports;
                            let old = &this.state.annotation_exports;
                            if !exports.is_current
                                || exports.load_generation != old.load_generation
                                || exports.tile != old.tile
                                || exports
                                    .layers
                                    .iter()
                                    .filter(|layer| layer.kind == kind)
                                    .nth(1)
                                    .is_none()
                            {
                                this.annotation_picker = None;
                            }
                        }
                        this.state = state;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                if receiver.changed().await.is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.bind_keys([KeyBinding::new(
            "cmd-t",
            ToggleSelectedToolEnabled,
            Some(KEY_CONTEXT),
        )]);
        Self {
            tools: Vec::new(),
            instances: HashMap::new(),
            state: PipelineState::default(),
            sender,
            focus_handle: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            focus_requested: None,
            add_menu: None,
            annotation_picker: None,
            drag_tool: None,
            drop_slot: None,
            busy_overlay: cx.new(|cx| BusyOverlay::new(true, cx)),
        }
    }

    /// Register a tool kind and its panel factory with the sidebar.
    pub fn register(&mut self, tool: ToolRegistration) {
        self.tools.push(tool);
    }

    /// Reveal the sidebar and dismiss its add-tool menu.
    pub fn reveal(&mut self, cx: &mut Context<Self>) {
        self.add_menu = None;
        self.annotation_picker = None;
        cx.emit(ToolSelected);
        cx.notify();
    }

    /// Request a new tool instance and reveal the sidebar.
    pub fn add_tool(&mut self, kind: &BackendToolType, cx: &mut Context<Self>) {
        let (reply, result) = tokio::sync::oneshot::channel();
        let _ = self.sender.send(PipelineCommand::AddTool {
            kind: kind.clone(),
            reply,
        });
        cx.spawn(async move |_, _| {
            let _ = result.await;
        })
        .detach();
        self.reveal(cx);
    }
    /// Return the current ordered tool summaries.
    fn pipeline_tools(&self) -> Vec<ToolSummary> {
        self.state.tools.clone()
    }
    /// Request removal of a tool and return focus to the sidebar.
    fn remove_tool(&self, id: ToolId, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.sender.send(PipelineCommand::RemoveTool(id));
        self.focus_handle.focus(window, cx);
        cx.notify();
    }
    /// Queue an enabled-state change for a tool instance.
    fn set_tool_enabled(&self, id: ToolId, enabled: bool) {
        let _ = self
            .sender
            .send(PipelineCommand::SetEnabled { id, enabled });
    }

    /// Flip the enabled state of the selected tool, for the ⌘T shortcut.
    fn toggle_selected_tool_enabled(
        &mut self,
        _: &ToggleSelectedToolEnabled,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        if let Some(tool) = self
            .state
            .selected_tool
            .and_then(|id| self.state.tools.iter().find(|tool| tool.id == id))
        {
            self.set_tool_enabled(tool.id, !tool.is_enabled);
        }
    }

    /// Show or hide a tool's channel toggles.
    fn toggle_channels_open(&mut self, id: ToolId, cx: &mut Context<Self>) {
        let tool = self.instances.entry(id).or_default();
        tool.channels_open = !tool.channels_open;
        cx.notify();
    }

    /// Select a tool and toggle its controls in the sidebar.
    fn toggle_expanded(&mut self, id: ToolId, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.sender.send(PipelineCommand::SelectTool(Some(id)));
        let tool = self.instances.entry(id).or_default();
        tool.expanded = !tool.expanded;
        if tool.expanded {
            self.focus_requested = Some(id);
        } else {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// Prompt for a pipeline archive to save or load.
    fn pipeline_file(save: bool, window: &Window, cx: &Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let dialog = FileDialog::new().add_filter("Strawberry pipeline", &["sbp"]);
            let file = if save {
                dialog.set_file_name("pipeline.sbp").save_file()
            } else {
                dialog.pick_file()
            };
            if let Some(path) = file {
                let _ = this.update(cx, |this, cx| {
                    let (reply, result) = tokio::sync::oneshot::channel();
                    let command = if save {
                        PipelineCommand::SavePipeline { path, reply }
                    } else {
                        PipelineCommand::LoadPipeline {
                            path,
                            cli: false,
                            reply,
                        }
                    };
                    let _ = this.sender.send(command);
                    cx.spawn(async move |_, _| {
                        if let Ok(Err(error)) = result.await {
                            eprintln!("Pipeline file operation failed: {error}");
                        }
                    })
                    .detach();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Open the only eligible export or show the chooser for this annotation kind.
    fn choose_annotation_export(
        &mut self,
        kind: AnnotationLayerKind,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let mut layers = self
            .state
            .annotation_exports
            .layers
            .iter()
            .copied()
            .filter(|layer| layer.kind == kind);
        let Some(first) = layers.next() else { return };
        if layers.next().is_none() {
            self.save_annotation_layer(first, window, cx);
        } else {
            self.annotation_picker = (self.annotation_picker != Some(kind)).then_some(kind);
        }
        cx.notify();
    }

    /// Capture the displayed tile and open a file dialog for one output layer.
    fn save_annotation_layer(
        &mut self,
        layer: AnnotationLayerId,
        window: &Window,
        cx: &Context<Self>,
    ) {
        let exports = &self.state.annotation_exports;
        let tile = exports.tile;
        let load_generation = exports.load_generation;
        let sender = self.sender.clone();
        self.annotation_picker = None;
        cx.spawn_in(window, async move |_, _| {
            let file_name = match layer.kind {
                AnnotationLayerKind::Counts => "counts.xml",
                AnnotationLayerKind::Traces => "paths.traces",
            };
            let dialog = match layer.kind {
                AnnotationLayerKind::Counts => FileDialog::new().add_filter("XML", &["xml"]),
                AnnotationLayerKind::Traces => {
                    FileDialog::new().add_filter("Traces", &["traces", "xml"])
                }
            };
            if let Some(path) = dialog.set_file_name(file_name).save_file() {
                let (reply, result) = tokio::sync::oneshot::channel();
                if sender
                    .send(PipelineCommand::SaveAnnotations {
                        layer,
                        tile,
                        load_generation,
                        path,
                        reply,
                    })
                    .is_ok()
                    && let Ok(Err(error)) = result.await
                {
                    eprintln!("Annotation export failed: {error}");
                }
            }
        })
        .detach();
    }

    /// Render the export buttons and a chooser anchored directly above the row.
    fn render_annotation_exports(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let exports = &self.state.annotation_exports;
        let buttons = [
            (AnnotationLayerKind::Counts, "Save Counts"),
            (AnnotationLayerKind::Traces, "Save Traces"),
        ];
        let mut row = div()
            .relative()
            .flex_none()
            .flex()
            .gap_2()
            .px_2()
            .pb_2()
            .children(
                buttons
                    .into_iter()
                    .filter(|(kind, _)| exports.layers.iter().any(|layer| layer.kind == *kind))
                    .map(|(kind, label)| {
                        Button::new(label)
                            .compact()
                            .flex_1()
                            .min_w_0()
                            .label(label)
                            .disabled(!exports.is_current)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.choose_annotation_export(kind, window, cx);
                            }))
                    }),
            );
        if let Some(kind) = self.annotation_picker.filter(|_| exports.is_current) {
            let labels = get_tool_instance_labels(
                &self
                    .state
                    .tools
                    .iter()
                    .map(|tool| tool.kind.clone())
                    .collect::<Vec<_>>(),
            );
            let choices = self
                .state
                .tools
                .iter()
                .zip(labels)
                .filter_map(|(tool, label)| {
                    let layer = AnnotationLayerId {
                        producer: tool.id,
                        kind,
                    };
                    exports.layers.contains(&layer).then_some((layer, label))
                });
            row = row.child(
                div()
                    .id("annotation-export-picker")
                    .absolute()
                    .bottom_full()
                    .left_0()
                    .right_0()
                    .max_h(px(240.0))
                    .overflow_y_scroll()
                    .p_2()
                    .bg(theme::SURFACE)
                    .border_1()
                    .border_color(theme::BORDER_MUTED)
                    .rounded_md()
                    .shadow_lg()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.annotation_picker = None;
                        cx.notify();
                    }))
                    .children(choices.map(|(layer, label)| {
                        Button::new(("annotation-export-choice", layer.producer.0))
                            .compact()
                            .w_full()
                            .variant(ButtonVariant::Ghost)
                            .label(label)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.save_annotation_layer(layer, window, cx);
                                cx.notify();
                            }))
                    })),
            );
        }
        row
    }

    /// Update the candidate insertion slot during a tool drag.
    fn track_drag(
        &mut self,
        row: usize,
        count: usize,
        bounds: Bounds<Pixels>,
        pointer: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let half_slot = SLOT_HEIGHT / 2.0;
        let below_top = row == 0 || f32::from(pointer.y) >= f32::from(bounds.top()) - half_slot;
        let above_bottom = row.saturating_add(1) == count
            || f32::from(pointer.y) < f32::from(bounds.bottom()) + half_slot;
        if below_top && above_bottom {
            let slot = if pointer.y < bounds.center().y {
                row
            } else {
                row.saturating_add(1)
            };
            if self.drop_slot != Some(slot) {
                self.drop_slot = Some(slot);
                cx.notify();
            }
        }
    }

    /// Queue the tool move represented by the current drop slot.
    fn commit_drop(&mut self, cx: &mut Context<Self>) {
        let dragged = self.drag_tool.take();
        let slot = self.drop_slot.take();
        if let (Some(id), Some(slot)) = (dragged, slot)
            && let Some(before) = reorder_target(&self.pipeline_tools(), id, slot)
        {
            let _ = self.sender.send(PipelineCommand::MoveTool { id, before });
        }
        cx.notify();
    }

    /// Build one tool card: its drop slot, its header and, when expanded, the controls every
    /// tool shares followed by the tool's own panel.
    fn render_row(
        &self,
        row: usize,
        count: usize,
        summary: &ToolSummary,
        label: String,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = summary.id;
        let Some(tool) = self.instances.get(&id) else {
            return div().into_any_element();
        };
        div()
            .flex()
            .flex_none()
            .flex_col()
            .child(drop_slot(self.drop_slot == Some(row)))
            .child(
                div()
                    .id(("pipeline-tool", id.0))
                    .flex()
                    .flex_none()
                    .flex_col()
                    .rounded_md()
                    .border_1()
                    .border_color(if self.state.selected_tool == Some(id) {
                        theme::ACCENT
                    } else {
                        theme::BORDER_MUTED
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, _| {
                            let _ = this.sender.send(PipelineCommand::SelectTool(Some(id)));
                        }),
                    )
                    .overflow_hidden()
                    .bg(theme::WINDOW_BG)
                    .when(self.drag_tool == Some(id), |el| el.opacity(0.4))
                    .child(self.render_header(row, summary, label, tool.expanded, cx))
                    .when(tool.expanded, |el| {
                        el.child(
                            div()
                                .border_t_1()
                                .border_color(theme::BORDER_MUTED)
                                .child(self.render_shared_controls(summary, tool, cx))
                                .children(tool.panel.as_ref().map(|panel| panel.view.clone())),
                        )
                    })
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<DraggedTool>, _, cx| {
                            this.track_drag(row, count, event.bounds, event.event.position, cx);
                        },
                    )),
            )
            .into_any_element()
    }

    /// Build a card's header: drag grip, disclosure and label, channel badge, and remove button.
    fn render_header(
        &self,
        row: usize,
        summary: &ToolSummary,
        label: String,
        expanded: bool,
        cx: &Context<Self>,
    ) -> Div {
        let id = summary.id;
        let payload = DraggedTool {
            id,
            label: label.clone(),
            width: px((f32::from(self.scroll.bounds().size.width) - 16.0).max(120.0)),
        };
        let entity = cx.entity();
        div()
            .flex()
            .items_center()
            .h(px(38.))
            .px_2()
            .bg(theme::SURFACE)
            .child(
                div()
                    .id(("tool-drag-handle", id.0))
                    .w(px(20.))
                    .h(px(24.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_sm()
                    .cursor_grab()
                    .hover(|style| style.bg(theme::CONTROL_HOVER))
                    .text_color(theme::TEXT_MUTED)
                    .child(drag_grip())
                    .tooltip(|_, cx| {
                        cx.new(|_| TooltipView {
                            text: "Drag to reorder".into(),
                        })
                        .into()
                    })
                    .on_drag(payload, move |dragged, _, _, cx| {
                        entity.update(cx, |this, cx| {
                            this.drag_tool = Some(dragged.id);
                            this.drop_slot = Some(row);
                            cx.notify();
                        });
                        cx.new(|_| ToolDragPreview(dragged.clone()))
                    }),
            )
            .child(
                Button::new(("tool-expand", id.0))
                    .variant(ButtonVariant::Ghost)
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .px_1()
                    .h_full()
                    .justify_start()
                    .aria_expanded(expanded)
                    .font_weight(FontWeight::MEDIUM)
                    .child(
                        div()
                            .w(px(20.))
                            .h(px(24.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::disclosure(expanded)
                                    .size(16.)
                                    .color(theme::TEXT_MUTED),
                            ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(if summary.is_enabled {
                                theme::TEXT
                            } else {
                                theme::TEXT_MUTED
                            })
                            .child(label),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.toggle_expanded(id, window, cx);
                    })),
            )
            .children(summary.channels.as_ref().and_then(render_channel_badge))
            .child(
                Button::new(("tool-remove", id.0))
                    .variant(ButtonVariant::Ghost)
                    .icon(Icon::x().size(16.).color(theme::TEXT_MUTED), "Remove tool")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.remove_tool(id, window, cx);
                    })),
            )
    }

    /// Build the controls every expanded card shows above the tool's own panel: the Enabled
    /// switch and, for tools that take a channel selection, the Channels section.
    fn render_shared_controls(
        &self,
        summary: &ToolSummary,
        tool: &InstancePanel,
        cx: &Context<Self>,
    ) -> Div {
        let id = summary.id;
        let enabled = summary.is_enabled;
        // Focus stays inside the card so ⌘T reaches the sidebar after a click on the switch,
        // which takes no focus itself. Buttons stop mouse-down propagation, so selection
        // happens in the capture phase.
        let focus = tool
            .panel
            .as_ref()
            .map_or_else(|| self.focus_handle.clone(), |panel| panel.focus.clone());
        div()
            .flex()
            .flex_col()
            .gap_3()
            .px_4()
            .pt_4()
            .when(tool.panel.is_none(), Styled::pb_4)
            .text_sm()
            .capture_any_mouse_down(cx.listener(move |this, _, window, cx| {
                let _ = this.sender.send(PipelineCommand::SelectTool(Some(id)));
                focus.focus(window, cx);
            }))
            .child(
                ToggleButton::new(
                    "Enabled".into(),
                    enabled,
                    move |this: &mut Self, _, _, _| this.set_tool_enabled(id, !enabled),
                )
                .with_keyboard_shortcut("⌘T")
                .with_no_margin()
                .render(cx),
            )
            .children(
                summary.channels.as_ref().and_then(|channels| {
                    render_channel_section(id, channels, tool.channels_open, cx)
                }),
            )
    }

    /// Build the choices offered by the add-tool picker.
    fn available_tools(&self) -> Vec<ToolChoice> {
        self.tools
            .iter()
            .map(|tool| ToolChoice {
                kind: tool.kind.clone(),
                label: tool.kind.get_label(),
            })
            .collect()
    }

    /// Open or close the add-tool picker.
    fn toggle_add_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.add_menu.take().is_some() {
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }
        let menu = cx.new(|cx| ToolPicker::new(self.available_tools(), cx));
        cx.subscribe_in(
            &menu,
            window,
            |this, _, event: &ToolPickerEvent, window, cx| match event {
                ToolPickerEvent::Selected(kind) => this.add_tool(kind, cx),
                ToolPickerEvent::Dismissed => {
                    this.add_menu = None;
                    this.focus_handle.focus(window, cx);
                    cx.notify();
                }
            },
        )
        .detach();
        menu.read(cx).focus_handle(cx).focus(window, cx);
        self.add_menu = Some(menu);
        cx.notify();
    }

    /// Build the add menu for the sidebar view.
    fn render_add_menu(&self) -> impl IntoElement + use<> {
        div()
            .id("add-tool-menu")
            .absolute()
            .bottom(px(60.))
            .left(px(8.))
            .right(px(8.))
            .children(self.add_menu.clone())
    }
}

impl Render for ToolSidebar {
    #[expect(
        clippy::too_many_lines,
        reason = "Keep sidebar layout and bindings together"
    )]
    /// Build the sidebar view and its interaction handlers.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.drag_tool.is_some() && !cx.has_active_drag() {
            self.drag_tool = None;
            self.drop_slot = None;
        }
        let pipeline = self.pipeline_tools();
        let kinds: Vec<_> = pipeline.iter().map(|tool| tool.kind.clone()).collect();
        let labels = get_tool_instance_labels(&kinds);
        let mut rows = Vec::new();
        for ((row, proxy), label) in pipeline.iter().enumerate().zip(labels) {
            let Some(definition) = self.tools.iter().find(|tool| tool.kind == proxy.kind) else {
                continue;
            };
            let tool = self.instances.entry(proxy.id).or_default();
            if tool.expanded {
                if tool.panel.is_none()
                    && let Some(factory) = &definition.factory
                {
                    tool.panel = Some(factory(proxy.id, window, cx));
                }
                if self.focus_requested == Some(proxy.id) {
                    tool.panel
                        .as_ref()
                        .map_or(&self.focus_handle, |panel| &panel.focus)
                        .focus(window, cx);
                    self.scroll.scroll_to_top_of_item(row);
                    self.focus_requested = None;
                }
            }
            rows.push(self.render_row(row, pipeline.len(), proxy, label, cx));
        }
        div()
            .id("pipeline-sidebar")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::toggle_selected_tool_enabled))
            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                if this.add_menu.take().is_some() {
                    this.focus_handle.focus(window, cx);
                    cx.notify();
                }
            }))
            .bg(theme::WINDOW_BG)
            .text_color(theme::TEXT)
            .child(
                div()
                    .h(px(44.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .border_b_1()
                    .border_color(theme::BORDER_MUTED)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Pipeline"),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(
                                Button::new("load-pipeline")
                                    .variant(ButtonVariant::Ghost)
                                    .compact()
                                    .label("Load")
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        Self::pipeline_file(false, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("save-pipeline")
                                    .variant(ButtonVariant::Ghost)
                                    .compact()
                                    .label("Save")
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        Self::pipeline_file(true, window, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("pipeline-stack")
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            if this.add_menu.take().is_some() {
                                this.focus_handle.focus(window, cx);
                                cx.notify();
                            }
                        }),
                    )
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .px_2()
                    .pb_2()
                    .when(pipeline.is_empty(), |el| {
                        el.child(
                            div()
                                .px_1()
                                .py_4()
                                .text_sm()
                                .text_color(theme::TEXT_MUTED)
                                .child("No tools added"),
                        )
                    })
                    .children(rows)
                    .child(drop_slot(self.drop_slot == Some(pipeline.len())))
                    .on_drop(cx.listener(|this, _: &DraggedTool, _, cx| this.commit_drop(cx))),
            )
            .when(
                !self.state.annotation_exports.layers.is_empty(),
                |element| element.child(self.render_annotation_exports(cx)),
            )
            .child(
                div()
                    .flex_none()
                    .h(px(56.))
                    .flex()
                    .items_center()
                    .p_2()
                    .border_t_1()
                    .border_color(theme::BORDER_MUTED)
                    .child(
                        Button::new("add-tool")
                            .large()
                            .w_full()
                            .child(Icon::plus())
                            .label("Add Tool")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_add_menu(window, cx);
                            })),
                    ),
            )
            .when(self.add_menu.is_some(), |el| {
                el.child(self.render_add_menu())
            })
            .child(self.busy_overlay.clone())
    }
}

/// Build the header badge summarising a channel selection, or `None` while it follows every
/// channel. It turns amber when selected channels have left the tool's input.
fn render_channel_badge(channels: &ToolChannels) -> Option<Div> {
    let ChannelSelection::Only {
        channels: selected, ..
    } = channels.get_selection()
    else {
        return None;
    };
    let lost = !channels.get_lost_channels().is_empty();
    let text = if selected.is_empty() {
        "None".to_string()
    } else {
        selected.to_string()
    };
    Some(
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .h(px(20.))
            .mr_1()
            .px(px(6.))
            .rounded_sm()
            .bg(theme::SURFACE_DEEP)
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .text_color(if lost {
                theme::WARNING
            } else {
                theme::TEXT_MUTED
            })
            .when(lost, |el| el.child(Icon::warning().color(theme::WARNING)))
            .child(text),
    )
}

/// Build the collapsible Channels section, or `None` until a pass has told the tool how many
/// channels its input has.
fn render_channel_section(
    id: ToolId,
    channels: &ToolChannels,
    open: bool,
    cx: &Context<ToolSidebar>,
) -> Option<Div> {
    let input_channel_count = channels.get_input_channel_count()?;
    Some(
        div()
            .flex()
            .flex_col()
            .gap_2()
            .min_w_0()
            .child(
                Button::new(("tool-channels-disclosure", id.0))
                    .variant(ButtonVariant::Ghost)
                    .compact()
                    // Sized like the Enabled label above, since both head shared controls.
                    .text_sm()
                    .justify_start()
                    .px_0()
                    .aria_expanded(open)
                    .child(Icon::disclosure(open).color(theme::TEXT_MUTED))
                    .label("Channels")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_channels_open(id, cx);
                    })),
            )
            .when(open, |el| {
                el.children(render_lost_channels_warning(
                    id,
                    channels.get_lost_channels(),
                    cx,
                ))
                .child(render_channel_toggles(
                    id,
                    &channels.get_processed_channels(),
                    input_channel_count,
                    cx,
                ))
            }),
    )
}

/// Build the dismissible warning naming selected channels the input no longer has, or `None`
/// when none were lost.
fn render_lost_channels_warning(
    id: ToolId,
    lost: &ChannelSet,
    cx: &Context<ToolSidebar>,
) -> Option<Div> {
    if lost.is_empty() {
        return None;
    }
    Some(
        div()
            .flex()
            .items_center()
            .gap_1()
            .py_1()
            .pl_2()
            .pr_1()
            .rounded_md()
            .bg(theme::SURFACE_DEEP)
            .text_xs()
            .text_color(theme::WARNING)
            .child(
                div()
                    .flex_none()
                    .child(Icon::warning().color(theme::WARNING)),
            )
            .child(div().flex_1().min_w_0().child(describe_lost_channels(lost)))
            .child(
                Button::new(("tool-dismiss-lost-channels", id.0))
                    .variant(ButtonVariant::Ghost)
                    .icon(Icon::x().color(theme::TEXT_MUTED), "Dismiss warning")
                    .size(px(20.))
                    .min_w(px(20.))
                    .min_h(px(20.))
                    .rounded_sm()
                    .on_click(cx.listener(move |this, _, _, _| {
                        let _ = this.sender.send(PipelineCommand::DismissLostChannels(id));
                    })),
            ),
    )
}

/// Build one toggle per input channel, highlighting the channels the tool processes.
fn render_channel_toggles(
    id: ToolId,
    processed: &ChannelSet,
    input_channel_count: usize,
    cx: &Context<ToolSidebar>,
) -> Div {
    tool_panel::segmented()
        .flex_wrap()
        .children((0..input_channel_count).map(|channel| {
            Button::new(("tool-channel", channel))
                .variant(ButtonVariant::Ghost)
                .compact()
                .w(px(CHANNEL_TOGGLE_WIDTH))
                .selected(processed.contains(channel))
                .label(describe_channel(channel))
                .on_click(cx.listener(move |this, _, _, _| {
                    let _ = this
                        .sender
                        .send(PipelineCommand::ToggleToolChannel { id, channel });
                }))
        }))
}

/// Build the visual handle used to drag a tool row.
fn drag_grip() -> impl IntoElement {
    div().flex().gap(px(2.5)).children((0..2).map(|_| {
        div()
            .flex()
            .flex_col()
            .gap(px(2.5))
            .children((0..3).map(|_| div().size(px(1.5)).rounded_full().bg(theme::TEXT_MUTED)))
    }))
}

/// Build an insertion target between sidebar tool rows.
fn drop_slot(active: bool) -> impl IntoElement {
    div()
        .h(px(SLOT_HEIGHT))
        .flex()
        .flex_none()
        .items_center()
        .child(
            div()
                .h(px(2.))
                .w_full()
                .rounded_full()
                .when(active, |el| el.bg(theme::ACCENT)),
        )
}

/// Resolve a visible insertion slot to the stable ID immediately after it.
#[expect(
    clippy::option_option,
    reason = "Distinguish an ignored drop from a move to the end of the stack"
)]
fn reorder_target(tools: &[ToolSummary], id: ToolId, slot: usize) -> Option<Option<ToolId>> {
    let from = tools.iter().position(|tool| tool.id == id)?;
    if slot > tools.len() || slot == from || slot == from.saturating_add(1) {
        return None;
    }
    Some(tools.get(slot).map(|tool| tool.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Build a pipeline state fixture for sidebar ordering tests.
    fn pipeline() -> Vec<ToolSummary> {
        [2, 5, 9]
            .into_iter()
            .map(|id| ToolSummary {
                id: ToolId(id),
                kind: BackendToolType::Contrast,
                is_enabled: id != 5,
                channels: None,
            })
            .collect()
    }
    #[test]
    /// Verify that sidebar reordering follows backend order and includes disabled tools.
    fn reorder_uses_backend_positions_and_includes_disabled_stack_items() {
        assert_eq!(
            reorder_target(&pipeline(), ToolId(9), 0),
            Some(Some(ToolId(2)))
        );
        assert_eq!(reorder_target(&pipeline(), ToolId(2), 3), Some(None));
        assert_eq!(
            reorder_target(&pipeline(), ToolId(9), 1),
            Some(Some(ToolId(5)))
        );
    }
    #[test]
    /// Verify that adjacent and invalid drop positions produce no tool move.
    fn adjacent_and_invalid_drops_do_not_reorder() {
        assert_eq!(reorder_target(&pipeline(), ToolId(5), 1), None);
        assert_eq!(reorder_target(&pipeline(), ToolId(5), 2), None);
        assert_eq!(reorder_target(&pipeline(), ToolId(5), 8), None);
        assert_eq!(reorder_target(&pipeline(), ToolId(30), 0), None);
        assert_eq!(reorder_target(&[], ToolId(5), 0), None);
    }
}
