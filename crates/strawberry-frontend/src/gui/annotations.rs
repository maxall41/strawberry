use std::{collections::HashMap, ops::Range, sync::Arc};

use gpui::{
    ClickEvent, Context, CursorStyle, Div, ElementId, FocusHandle, FontWeight, IntoElement,
    KeyDownEvent, MouseButton, Pixels, PromptLevel, Render, Rgba, Role, ScrollHandle,
    ScrollStrategy, Stateful, Toggled, UniformListScrollHandle, Window, div, prelude::*, px,
    uniform_list,
};
use rfd::AsyncFileDialog;
use strawberry_types::{
    AnnotationCommand, AnnotationDetails, AnnotationEdit, AnnotationLayerKey, AnnotationLayerKind,
    AnnotationLayerSummary, AnnotationLayerTarget, AnnotationSnapshot, CanvasTarget, CommandSender,
    CountData, CountTypeSummary, DraftResolution, PipelineCommand, PositionTraces,
    get_count_type_color,
};
use tokio::sync::oneshot;

use super::{
    Button, ButtonVariant, icon::Icon, text_buffer::TextBuffer, theme, tool_panel,
    tooltip::TooltipView,
};

const COUNT_ROW_HEIGHT: f32 = 36.0;
const MAX_VISIBLE_COUNT_ROWS: usize = 6;

/// In-progress editing of a layer name.
struct RenameLayer {
    target: AnnotationLayerTarget,
    text: TextBuffer,
    select_all: bool,
}

pub struct AnnotationPanel {
    sender: CommandSender,
    target: Option<CanvasTarget>,
    snapshot: Arc<AnnotationSnapshot>,
    output_current: bool,
    show_markers: bool,
    layers_scroll: ScrollHandle,
    count_types_scroll: ScrollHandle,
    draft_segments_scroll: ScrollHandle,
    trace_paths_scroll: ScrollHandle,
    counts_scroll: UniformListScrollHandle,
    layer_focus: tool_panel::ListFocus<AnnotationLayerKey>,
    count_type_focus: tool_panel::ListFocus<u16>,
    rename: Option<RenameLayer>,
    rename_focus: FocusHandle,
    file_dialog_open: bool,
    error: Option<String>,
}

impl AnnotationPanel {
    /// Create a panel that follows the displayed image and its annotation snapshot.
    pub fn new(sender: CommandSender, cx: &Context<Self>) -> Self {
        Self {
            sender,
            target: None,
            snapshot: Arc::default(),
            output_current: false,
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
            error: None,
        }
    }

    /// Refresh layer controls and keep the reviewed count within the visible list.
    pub fn show(
        &mut self,
        target: Option<CanvasTarget>,
        snapshot: Arc<AnnotationSnapshot>,
        output_current: bool,
        cx: &mut Context<Self>,
    ) {
        if self.target.map(|canvas| canvas.load_generation)
            != target.map(|canvas| canvas.load_generation)
        {
            self.rename = None;
            self.error = None;
        }
        if let Some(rename) = &self.rename
            && snapshot.selected != Some(rename.target)
        {
            self.rename = None;
        }
        let old_review = get_review_index(&self.snapshot);
        if let Some(index) = get_review_index(&snapshot)
            && (old_review != Some(index) || self.snapshot.selected != snapshot.selected)
        {
            self.counts_scroll
                .scroll_to_item(index, ScrollStrategy::Nearest);
        }
        self.target = target;
        self.snapshot = snapshot;
        self.output_current = output_current;
        cx.notify();
    }

    /// Return whether an annotation file can currently be loaded.
    #[must_use]
    pub const fn can_load(&self) -> bool {
        self.target.is_some() && !self.file_dialog_open
    }

    /// Return whether the selected annotation layer can currently be saved.
    #[must_use]
    pub fn can_save(&self) -> bool {
        !self.file_dialog_open
            && self.get_selected_layer().is_some_and(|layer| {
                self.output_current || matches!(layer.target.layer, AnnotationLayerKey::Manual(_))
            })
    }

    /// Find the current selection among the displayed layers.
    fn get_selected_layer(&self) -> Option<&AnnotationLayerSummary> {
        let selected = self.snapshot.selected?;
        self.snapshot
            .layers
            .iter()
            .find(|layer| layer.target == selected)
    }

    /// Queue an operation against the displayed frame.
    fn send(&self, command: AnnotationCommand) {
        if let Some(target) = self.target {
            send_command(&self.sender, target, command);
        }
    }

    /// Start editing the selected manual layer's name inline.
    fn begin_rename(
        &mut self,
        layer: &AnnotationLayerSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut text = TextBuffer::new(layer.name.clone());
        text.move_cursor(layer.name.len());
        self.rename = Some(RenameLayer {
            target: layer.target,
            text,
            select_all: true,
        });
        self.rename_focus.focus(window, cx);
        cx.notify();
    }

    /// Submit a nonempty name to the layer the user started renaming.
    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self.rename.take() else {
            return;
        };
        let name = edit.text.text().trim();
        if name.is_empty() {
            self.rename = Some(edit);
            return;
        }
        self.send(AnnotationCommand::RenameLayer {
            target: edit.target,
            name: name.to_owned(),
        });
        cx.notify();
    }

    /// Handle text editing keys while an inline layer rename field has focus.
    fn handle_rename_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(rename) = &mut self.rename else {
            return;
        };
        let stroke = &event.keystroke;
        match stroke.key.as_str() {
            "enter" => self.commit_rename(cx),
            "escape" => self.rename = None,
            "a" if stroke.modifiers.platform => rename.select_all = true,
            "v" if stroke.modifiers.platform => {
                if let Some(value) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    let text = value.lines().next().unwrap_or_default();
                    insert_name_text(rename, text);
                }
            }
            "backspace" | "delete" => {
                if rename.select_all || stroke.modifiers.platform {
                    rename.text = TextBuffer::default();
                } else {
                    let cursor = rename.text.cursor();
                    let end = if stroke.key == "backspace" {
                        rename.text.find_boundary_before(cursor)
                    } else {
                        rename.text.find_boundary_after(cursor)
                    };
                    rename.text.delete_to(end);
                }
                rename.select_all = false;
            }
            "left" | "right" => {
                let cursor = rename.text.cursor();
                let destination = if stroke.key == "left" {
                    rename.text.find_boundary_before(cursor)
                } else {
                    rename.text.find_boundary_after(cursor)
                };
                rename.text.move_cursor(destination);
                rename.select_all = false;
            }
            _ if !stroke.modifiers.platform && !stroke.modifiers.control => {
                if let Some(text) = stroke
                    .key_char
                    .as_deref()
                    .filter(|text| !text.chars().any(char::is_control))
                {
                    insert_name_text(rename, text);
                }
            }
            _ => {}
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Move layer selection with up and down arrow keys.
    fn navigate_layers(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.rename.is_some() {
            return;
        }
        let Some(direction) = tool_panel::ListDirection::from_key(event) else {
            return;
        };
        let keys: Vec<_> = self
            .snapshot
            .layers
            .iter()
            .map(|layer| layer.target.layer)
            .collect();
        let current = self.layer_focus.focused_index(&keys, window).or_else(|| {
            self.snapshot
                .selected
                .and_then(|selected| keys.iter().position(|&key| key == selected.layer))
        });
        let Some(target) = tool_panel::next_list_index(current, keys.len(), direction) else {
            return;
        };
        let Some(&key) = keys.get(target) else {
            return;
        };
        self.send(AnnotationCommand::SelectLayer(key));
        self.layer_focus.focus(key, window, cx);
        self.layers_scroll.scroll_to_item(target);
        cx.stop_propagation();
        cx.notify();
    }

    /// Move active count type selection with up and down arrow keys.
    fn navigate_count_types(
        &self,
        target: AnnotationLayerTarget,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(direction) = tool_panel::ListDirection::from_key(event) else {
            return;
        };
        let Some(AnnotationDetails::Counts {
            types, active_type, ..
        }) = &self.snapshot.details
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
        layer: &AnnotationLayerSummary,
        window: &Window,
        cx: &Context<Self>,
    ) {
        let command = AnnotationCommand::DeleteLayer {
            target: layer.target,
        };
        if !layer.has_records && !layer.has_drafts {
            self.send(command);
            return;
        }
        let Some(target) = self.target else {
            return;
        };
        let name = layer.name.clone();
        let sender = self.sender.clone();
        cx.spawn_in(window, async move |_, cx| {
            let answer = cx
                .prompt(
                    PromptLevel::Warning,
                    &format!("Delete {name}?"),
                    Some("This deletes all annotations in the layer."),
                    &["Delete", "Cancel"],
                )
                .await;
            if answer.ok() == Some(0) {
                send_command(&sender, target, command);
            }
        })
        .detach();
    }

    /// Open a file chooser for either of the two annotation formats.
    pub fn open_load_dialog(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(target) = self.target.filter(|_| !self.file_dialog_open) else {
            return;
        };
        self.file_dialog_open = true;
        self.error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let file = AsyncFileDialog::new()
                .add_filter("Strawberry counts", &["sbcounts"])
                .add_filter("Strawberry traces", &["sbtraces"])
                .pick_file()
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.file_dialog_open = false;
                if let Some(file) = file {
                    let path = file.path().to_path_buf();
                    let extension = path.extension().and_then(|extension| extension.to_str());
                    let kind = extension.and_then(|extension| {
                        [AnnotationLayerKind::Counts, AnnotationLayerKind::Traces]
                            .into_iter()
                            .find(|&kind| {
                                extension.eq_ignore_ascii_case(get_extension_for_kind(kind))
                            })
                    });
                    if let Some(kind) = kind {
                        send_command(
                            &panel.sender,
                            target,
                            AnnotationCommand::Load { path, kind },
                        );
                    } else {
                        panel.error = Some("Choose a .sbcounts or .sbtraces file.".to_owned());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Resolve drafts before opening the whole-layer save dialog.
    pub fn open_save_dialog(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(canvas) = self.target.filter(|_| !self.file_dialog_open) else {
            return;
        };
        let Some(layer) = self.get_selected_layer().cloned() else {
            return;
        };
        self.file_dialog_open = true;
        self.error = None;
        cx.notify();
        let sender = self.sender.clone();
        cx.spawn_in(window, async move |this, cx| {
            let resolution = if layer.has_drafts {
                match cx
                    .prompt(
                        PromptLevel::Info,
                        "Save traces with drafts?",
                        Some("Applies to drafts on all planes."),
                        &[
                            "Commit Drafts and Save",
                            "Discard Drafts and Save",
                            "Cancel",
                        ],
                    )
                    .await
                    .ok()
                {
                    Some(0) => Some(DraftResolution::Commit),
                    Some(1) => Some(DraftResolution::Discard),
                    _ => None,
                }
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
                    send_command(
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
                panel.file_dialog_open = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// Build a dismissible error banner for file dialog validation issues.
    fn render_error_banner(error: String, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .items_center()
            .gap_1()
            .py_1()
            .pl_2()
            .pr_1()
            .rounded_md()
            .border_1()
            .border_color(theme::BORDER_MUTED)
            .bg(theme::SURFACE_DEEP)
            .text_xs()
            .text_color(theme::DANGER_TEXT)
            .child(
                div()
                    .flex_none()
                    .child(Icon::warning().color(theme::DANGER_TEXT)),
            )
            .child(div().flex_1().min_w_0().child(error))
            .child(
                Button::new("dismiss-annotation-error")
                    .variant(ButtonVariant::Ghost)
                    .icon(Icon::x().color(theme::TEXT_MUTED), "Dismiss error")
                    .size(px(20.))
                    .min_w(px(20.))
                    .min_h(px(20.))
                    .rounded_sm()
                    .on_click(cx.listener(|panel, _, _, cx| {
                        panel.error = None;
                        cx.notify();
                    })),
            )
    }

    /// Render one selectable layer row with kind icon, visibility, and inline actions.
    fn render_layer_row(&self, layer: &AnnotationLayerSummary, cx: &Context<Self>) -> Div {
        let key = layer.target.layer;
        let selected = self.snapshot.selected == Some(layer.target);
        let editable = matches!(key, AnnotationLayerKey::Manual(_));
        let id = format_layer_id(key);
        let renaming = self
            .rename
            .as_ref()
            .filter(|edit| edit.target == layer.target);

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
            .on_click(cx.listener(move |panel, _, _, cx| {
                cx.stop_propagation();
                if panel
                    .rename
                    .as_ref()
                    .is_some_and(|edit| edit.target.layer == key)
                {
                    return;
                }
                panel.rename = None;
                panel.send(AnnotationCommand::SelectLayer(key));
                cx.notify();
            }))
            .child(tool_panel::radio_indicator(selected, theme::ACCENT));

        if let Some(edit) = renaming {
            row = self.render_layer_rename_controls(row, edit, cx);
        } else {
            row = Self::render_layer_display_controls(row, layer, &id, selected, editable, cx);
        }

        div().flex().flex_col().flex_none().min_w_0().child(row)
    }

    /// Populate a layer row with its kind icon, name, badge, visibility, and delete controls.
    fn render_layer_display_controls(
        row: Stateful<Div>,
        layer: &AnnotationLayerSummary,
        id: &str,
        selected: bool,
        editable: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let key = layer.target.layer;
        let layer_for_rename = layer.clone();
        let layer_for_delete = layer.clone();
        let kind_icon = match layer.kind {
            AnnotationLayerKind::Counts => Icon::place_count(),
            AnnotationLayerKind::Traces => Icon::smart_trace(),
        }
        .size(13.)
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

        if editable {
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
                    panel.begin_rename(&layer_for_rename, window, cx);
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
                        .h(px(18.))
                        .flex()
                        .items_center()
                        .px(px(5.))
                        .rounded_sm()
                        .bg(theme::SURFACE)
                        .border_1()
                        .border_color(theme::BORDER_MUTED)
                        .text_xs()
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
            .when(editable, |row| {
                row.child(
                    Button::new(ElementId::Name(format!("delete-{id}").into()))
                        .variant(ButtonVariant::Delete)
                        .tooltip_text("Delete layer")
                        .aria_label("Delete layer")
                        .on_click(cx.listener(move |panel, _, window, cx| {
                            panel.confirm_delete_layer(&layer_for_delete, window, cx);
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
        let (before, after) = if edit.select_all {
            (edit.text.text(), "")
        } else {
            let cursor = edit.text.cursor();
            (
                edit.text.text().get(..cursor).unwrap_or_default(),
                edit.text.text().get(cursor..).unwrap_or_default(),
            )
        };
        row.child(
            div()
                .id("annotation-layer-name")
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
                        .when(edit.select_all, |el| el.bg(theme::ACCENT))
                        .child(before.to_owned()),
                )
                .when(!edit.select_all, |el| {
                    el.child(div().flex_none().w(px(1.)).h(px(14.)).bg(theme::TEXT))
                })
                .child(div().flex_none().child(after.to_owned())),
        )
        .child(
            Button::new("save-annotation-name")
                .compact()
                .label("Save")
                .disabled(edit.text.text().trim().is_empty())
                .on_click(cx.listener(|panel, _, _, cx| panel.commit_rename(cx))),
        )
        .child(
            Button::new("cancel-annotation-rename")
                .variant(ButtonVariant::Ghost)
                .icon(Icon::x(), "Cancel rename")
                .tooltip_text("Cancel rename")
                .on_click(cx.listener(|panel, _, _, cx| {
                    panel.rename = None;
                    cx.notify();
                })),
        )
    }

    /// Build the list and creation controls for the displayed grid's layers.
    fn render_layers(&self, cx: &Context<Self>) -> Div {
        let keys: Vec<_> = self
            .snapshot
            .layers
            .iter()
            .map(|layer| layer.target.layer)
            .collect();
        self.layer_focus.sync(&keys, cx);

        let list = tool_panel::list("annotation-layers", &self.layers_scroll)
            .role(Role::RadioGroup)
            .on_key_down(cx.listener(Self::navigate_layers))
            .when(self.snapshot.layers.is_empty(), |el| {
                el.child(tool_panel::empty("No annotation layers"))
            })
            .children(
                self.snapshot
                    .layers
                    .iter()
                    .map(|layer| self.render_layer_row(layer, cx)),
            );

        let create_buttons = tool_panel::file_actions().children(
            [
                (AnnotationLayerKind::Counts, "Count layer"),
                (AnnotationLayerKind::Traces, "Trace layer"),
            ]
            .map(|(kind, label)| {
                Button::new(label)
                    .compact()
                    .flex_1()
                    .min_w_0()
                    .child(Icon::plus())
                    .label(label)
                    .disabled(self.target.is_none())
                    .on_click(cx.listener(move |panel, _, _, _| {
                        panel.send(AnnotationCommand::CreateLayer(kind));
                    }))
            }),
        );

        let convert_target = self
            .get_selected_layer()
            .filter(|layer| matches!(layer.target.layer, AnnotationLayerKey::Generated(_)))
            .map(|layer| layer.target);

        tool_panel::section("Layers")
            .child(list)
            .child(create_buttons)
            .when_some(convert_target, |section, target| {
                section.child(
                    Button::new("convert-annotation-layer")
                        .compact()
                        .w_full()
                        .label("Convert to manual")
                        .disabled(!self.output_current)
                        .on_click(cx.listener(move |panel, _, _, _| {
                            panel.send(AnnotationCommand::ConvertToManual(target));
                        })),
                )
            })
    }

    /// Build the count layer section: count types and marker review list.
    fn render_counts_section(
        &self,
        target: AnnotationLayerTarget,
        types: &[CountTypeSummary],
        active_type: Option<u16>,
        counts: &HashMap<u16, Vec<CountData>>,
        review_index: Option<usize>,
        cx: &Context<Self>,
    ) -> Div {
        let editable = matches!(target.layer, AnnotationLayerKey::Manual(_));
        let marker_count = active_type
            .and_then(|id| counts.get(&id))
            .map_or(0, Vec::len);

        tool_panel::section("Count types")
            .child(self.render_count_types(target, types, active_type, counts, editable, cx))
            .child(div().h(px(1.)).bg(theme::BORDER_MUTED))
            .child(self.render_count_markers(target, active_type, marker_count, review_index, cx))
    }

    /// Build the bordered count types list and its add-type action.
    fn render_count_types(
        &self,
        target: AnnotationLayerTarget,
        types: &[CountTypeSummary],
        active_type: Option<u16>,
        counts: &HashMap<u16, Vec<CountData>>,
        editable: bool,
        cx: &Context<Self>,
    ) -> Div {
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
                self.render_count_type_row(target, kind, count, selected, editable, cx)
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
                        .on_click(cx.listener(move |panel, _, _, _| {
                            panel.send(AnnotationCommand::Edit {
                                target,
                                edit: AnnotationEdit::AddCountType,
                            });
                        })),
                )
            })
    }

    /// Render one selectable count type row with color indicator, count, and visibility.
    fn render_count_type_row(
        &self,
        target: AnnotationLayerTarget,
        kind: &CountTypeSummary,
        count: usize,
        selected: bool,
        editable: bool,
        cx: &Context<Self>,
    ) -> Div {
        let id = kind.id;
        let color: Rgba = get_count_type_color(id).into();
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

        div().flex().flex_col().flex_none().min_w_0().child(
            tool_panel::row()
                .id(("count-type-row", u64::from(id)))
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
                .on_click(cx.listener(move |panel, _, _, cx| {
                    cx.stop_propagation();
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
                    row.child(
                        Button::new(("show-count-type", u64::from(id)))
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
                        Button::new(("delete-count-type", u64::from(id)))
                            .variant(ButtonVariant::Delete)
                            .tooltip_text("Delete count type")
                            .aria_label("Delete count type")
                            .on_click(cx.listener(move |panel, _, _, _| {
                                panel.send(AnnotationCommand::Edit {
                                    target,
                                    edit: AnnotationEdit::DeleteCountType(id),
                                });
                            })),
                    )
                }),
        )
    }

    /// Show the collapsible virtualized marker list and Previous/Next review controls.
    fn render_count_markers(
        &self,
        target: AnnotationLayerTarget,
        active_type: Option<u16>,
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
                    (false, "Prev", "Previous count (←)"),
                    (true, "Next", "Next count (→)"),
                ]
                .map(|(forward, text, tooltip)| {
                    Button::new(text)
                        .variant(ButtonVariant::Ghost)
                        .compact()
                        .label(text)
                        .tooltip_text(tooltip)
                        .disabled(marker_count == 0)
                        .on_click(cx.listener(move |panel, _, _, _| {
                            panel.send(AnnotationCommand::Edit {
                                target,
                                edit: AnnotationEdit::NavigateCounts { forward },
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
        active_type: Option<u16>,
        marker_count: usize,
        cx: &Context<Self>,
    ) -> Div {
        let Some(type_id) = active_type.filter(|_| marker_count > 0) else {
            return div()
                .w_full()
                .min_w_0()
                .border_1()
                .border_color(theme::BORDER)
                .rounded_md()
                .bg(theme::SURFACE_DEEP)
                .child(tool_panel::empty("No counts on this plane"));
        };

        let editable = matches!(target.layer, AnnotationLayerKey::Manual(_));
        let dot_color: Rgba = get_count_type_color(type_id).into();
        let list_height =
            f32::from(Pixels::from(marker_count.min(MAX_VISIBLE_COUNT_ROWS))) * COUNT_ROW_HEIGHT;

        div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .border_1()
            .border_color(theme::BORDER)
            .rounded_md()
            .bg(theme::SURFACE_DEEP)
            .child(
                uniform_list(
                    "annotation-count-records",
                    marker_count,
                    cx.processor(move |panel, range: Range<usize>, _, cx| {
                        let Some(AnnotationDetails::Counts {
                            counts,
                            review_index,
                            ..
                        }) = &panel.snapshot.details
                        else {
                            return Vec::new();
                        };
                        let Some(markers) = counts.get(&type_id) else {
                            return Vec::new();
                        };
                        range
                            .filter_map(|index| {
                                let marker = markers.get(index)?;
                                Some(Self::render_count_marker_row(
                                    target,
                                    type_id,
                                    index,
                                    marker,
                                    dot_color,
                                    *review_index == Some(index),
                                    editable,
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

    #[expect(
        clippy::too_many_arguments,
        reason = "Keep count marker row data and interaction state together"
    )]
    /// Render one count marker row with index, coordinates, and optional delete button.
    fn render_count_marker_row(
        target: AnnotationLayerTarget,
        type_id: u16,
        index: usize,
        marker: &CountData,
        dot_color: Rgba,
        selected: bool,
        editable: bool,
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
                .on_click(cx.listener(move |panel, _, _, cx| {
                    cx.stop_propagation();
                    panel.send(AnnotationCommand::Edit {
                        target,
                        edit: AnnotationEdit::ReviewCount { type_id, index },
                    });
                }))
                .child(
                    div()
                        .flex_none()
                        .size(px(6.))
                        .rounded_full()
                        .bg(dot_color),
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
                .when(editable, |row| {
                    row.child(
                        Button::new(("delete-count", index))
                            .variant(ButtonVariant::Delete)
                            .tooltip_text("Delete count")
                            .aria_label("Delete count")
                            .on_click(cx.listener(move |panel, _, _, _| {
                                panel.send(AnnotationCommand::Edit {
                                    target,
                                    edit: AnnotationEdit::DeleteCount { type_id, index },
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
                .tooltip_text("Commit segments to a path (⌘C)")
                .on_click(cx.listener(move |panel, _, _, _| {
                    panel.send(AnnotationCommand::Edit {
                        target,
                        edit: AnnotationEdit::CommitPath,
                    });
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
        let records = self
            .get_selected_layer()
            .zip(self.snapshot.details.as_ref());

        let mut content = tool_panel::panel()
            .when_some(self.error.clone(), |panel, error| {
                panel.child(Self::render_error_banner(error, cx))
            })
            .child(self.render_layers(cx));

        if let Some((layer, records)) = records {
            match records {
                AnnotationDetails::Counts {
                    types,
                    active_type,
                    counts,
                    review_index,
                } => {
                    content = content.child(self.render_counts_section(
                        layer.target,
                        types,
                        *active_type,
                        counts,
                        *review_index,
                        cx,
                    ));
                }
                AnnotationDetails::Traces(traces) => {
                    let editable = matches!(layer.target.layer, AnnotationLayerKey::Manual(_));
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
            .on_key_down(cx.listener(|panel, event, _, cx| {
                if panel.rename.is_none()
                    && let Some(command) = annotation_shortcut(&panel.snapshot, event)
                {
                    panel.send(command);
                    cx.stop_propagation();
                }
            }))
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

/// Recognize review and trace shortcuts in the canvas or annotation panel.
pub fn annotation_shortcut(
    snapshot: &AnnotationSnapshot,
    event: &KeyDownEvent,
) -> Option<AnnotationCommand> {
    let target = snapshot.selected?;
    let key = &event.keystroke;
    let edit = match snapshot.details.as_ref()? {
        AnnotationDetails::Counts {
            active_type,
            counts,
            ..
        } if !key.modifiers.modified() => {
            let count_type = active_type.as_ref()?;
            if counts.get(count_type).is_none_or(Vec::is_empty) {
                return None;
            }
            AnnotationEdit::NavigateCounts {
                forward: match key.key.as_str() {
                    "left" => false,
                    "right" => true,
                    _ => return None,
                },
            }
        }
        AnnotationDetails::Traces(traces)
            if key.modifiers.platform
                && !key.modifiers.shift
                && key.key == "c"
                && matches!(target.layer, AnnotationLayerKey::Manual(_))
                && !traces.current_path_segments.is_empty() =>
        {
            AnnotationEdit::CommitPath
        }
        _ => return None,
    };
    Some(AnnotationCommand::Edit { target, edit })
}

/// Return the reviewed row index for a count layer.
const fn get_review_index(snapshot: &AnnotationSnapshot) -> Option<usize> {
    match &snapshot.details {
        Some(AnnotationDetails::Counts { review_index, .. }) => *review_index,
        _ => None,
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

/// Add new name text, replacing the selected name if appropriate.
fn insert_name_text(rename: &mut RenameLayer, text: &str) {
    if rename.select_all {
        rename.text = TextBuffer::default();
        rename.select_all = false;
    }
    rename.text.insert(text);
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

/// Queue an operation with the frame captured before any file or confirmation dialog.
fn send_command(sender: &CommandSender, target: CanvasTarget, command: AnnotationCommand) {
    let _ = sender.send(PipelineCommand::Annotations {
        target,
        command,
        reply: oneshot::channel().0,
    });
}
