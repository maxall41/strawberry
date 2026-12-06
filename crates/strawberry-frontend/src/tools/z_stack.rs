use std::sync::{Arc, PoisonError, RwLock};

use gpui::{
    App, Context, FocusHandle, Focusable, MouseButton, MouseDownEvent, Window, div, prelude::*,
};
use strawberry_processing::z_stack::ZStackMethod;
use strawberry_types::{
    CommandSender, PipelineObjectMessage, ToolFrontend, ToolId, ToolState, ZStackMessage,
    ZStackState,
};

use super::{FrontendMessageHandler, ToolBase, spawn_message_processor};
use crate::gui::{Button, ButtonVariant, tool_panel};

pub struct ZStackView {
    state: Arc<RwLock<ZStackState>>,
    base: ToolBase,
}

impl ZStackView {
    /// Create the method selector for one Z Stack tool instance.
    pub fn new(id: ToolId, command_sender: CommandSender, cx: &App) -> Self {
        Self {
            state: Arc::new(RwLock::new(ZStackState::default())),
            base: ToolBase::new(command_sender, id, cx.focus_handle()),
        }
    }
}

impl Focusable for ZStackView {
    /// Return the handle used to focus this tool panel.
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.base.focus_handle.clone()
    }
}

impl FrontendMessageHandler for ZStackView {
    type State = ZStackState;

    /// Return the watched settings used to display the current method.
    fn state_arc(&self) -> Arc<RwLock<Self::State>> {
        self.state.clone()
    }

    /// Return the tool connection and metadata.
    fn base(&self) -> &ToolBase {
        &self.base
    }

    /// Return mutable access to the tool connection.
    fn base_mut(&mut self) -> &mut ToolBase {
        &mut self.base
    }

    /// Extract the settings sent by the Z Stack backend.
    fn extract_state(tool_state: ToolState) -> Option<Self::State> {
        if let ToolState::ZStackState(state) = tool_state {
            Some(state)
        } else {
            None
        }
    }
}

impl ToolFrontend for ZStackView {
    /// Subscribe to method changes when this instance's controls open.
    fn initialize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.base.connect() {
            spawn_message_processor(self, window, cx);
        }
    }
}

impl Render for ZStackView {
    /// Show the projection methods and the one currently applied.
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .method;
        let method_rows = [
            [
                (ZStackMethod::Sobel, "Sobel"),
                (ZStackMethod::Average, "Average"),
            ],
            [
                (ZStackMethod::Max, "Max"),
                (ZStackMethod::Wavelet, "Wavelet"),
            ],
        ];
        tool_panel::panel()
            .track_focus(&self.focus_handle(cx))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.base.select();
                    this.focus_handle(cx).focus(window, cx);
                }),
            )
            .child(
                tool_panel::section("Method").child(tool_panel::segmented().flex_col().children(
                    method_rows.into_iter().map(|row| {
                        div().flex().gap_1().w_full().children(row.into_iter().map(
                            |(method, label)| {
                                Button::new(label)
                                    .variant(ButtonVariant::Ghost)
                                    .compact()
                                    .flex_1()
                                    .min_w_0()
                                    .label(label)
                                    .selected(method == selected)
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        let message = PipelineObjectMessage::ZStackMessage(
                                            ZStackMessage::SetMethod(method),
                                        );
                                        if let Err(error) = this.base.send_to_backend(message) {
                                            eprintln!("Failed to set Z stack method: {error}");
                                        }
                                    }))
                            },
                        ))
                    }),
                )),
            )
    }
}
