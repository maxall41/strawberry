use crate::gui::Button;
use crate::gui::theme;
use std::sync::{Arc, RwLock};
use strawberry_types::{CommandSender, ToolId};

use gpui::{
    App, Context, Entity, FocusHandle, Focusable, FontWeight, MouseDownEvent, Window, div,
    prelude::*,
};

use crate::gui::ToggleButton;
use crate::gui::value_control::{ValueControl, ValueControlConfig, ValueControlEvent};
use crate::tools::{FrontendMessageHandler, spawn_message_processor};
use strawberry_types::{PipelineObjectMessage, SobelMessage, SobelState, ToolState};

use strawberry_types::ToolFrontend;

pub struct SobelView {
    pub state: Arc<RwLock<SobelState>>,
    pub threshold_control: Option<Entity<ValueControl>>,
    pub base: crate::tools::base::ToolBase,
}

impl Focusable for SobelView {
    /// Return the focus handle used for keyboard interaction.
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.base.focus_handle.clone()
    }
}

impl SobelView {
    /// Create the sobel tool view and its initial controls.
    pub fn new(id: ToolId, command_sender: CommandSender, cx: &App) -> Self {
        Self {
            state: Arc::new(RwLock::new(SobelState::default())),
            threshold_control: None,
            base: crate::tools::base::ToolBase::new(command_sender, id, cx.focus_handle()),
        }
    }

    /// Start receiving backend state updates for this tool view.
    fn process_messages(&mut self, window: &Window, cx: &Context<Self>) {
        spawn_message_processor(self, window, cx);
    }

    /// Toggle thresholding of the Sobel output.
    fn toggle_threshold_enabled(&self, current_value: bool) {
        if let Err(e) = self
            .base
            .send_to_backend(PipelineObjectMessage::SobelMessage(
                SobelMessage::ToggleThreshold(!current_value),
            ))
        {
            eprintln!("Failed to send toggle threshold command: {e}");
        }
    }

    /// Send the updated threshold value to the backend.
    fn update_threshold_value(&self, threshold_value: f32) {
        if let Err(e) = self
            .base
            .send_to_backend(PipelineObjectMessage::SobelMessage(
                SobelMessage::SetThreshold(threshold_value),
            ))
        {
            eprintln!("Failed to send threshold value update: {e}");
        }
    }

    /// Apply the new threshold while retaining the other settings.
    fn adjust_threshold(&self, new_threshold: f32) {
        let clamped_threshold = new_threshold.clamp(0.0, 1.0);
        self.update_threshold_value(clamped_threshold);
    }

    /// Build the threshold toggle for the sobel view.
    fn render_threshold_toggle(state: &SobelState, cx: &Context<Self>) -> impl IntoElement + use<> {
        let threshold_enabled = state.use_threshold;
        ToggleButton::new(
            "Use Threshold".to_string(),
            threshold_enabled,
            move |this: &mut Self,
                  _event: &MouseDownEvent,
                  _window: &mut Window,
                  _cx: &mut Context<Self>| {
                this.toggle_threshold_enabled(threshold_enabled);
            },
        )
        .with_no_margin()
        .render(cx)
    }

    /// Build the preset button for the sobel view.
    fn render_preset_button(
        label: String,
        threshold_value: f32,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        Button::new(gpui::ElementId::Name(
            format!("render_preset_button-{label}").into(),
        ))
        .large()
        .label(label)
        .on_click(cx.listener(
            move |this: &mut Self,
                  _event: &gpui::ClickEvent,
                  _window: &mut Window,
                  _cx: &mut Context<Self>| {
                this.update_threshold_value(threshold_value);
            },
        ))
    }

    /// Build the threshold preset buttons for the sobel view.
    fn render_presets_section(cx: &Context<Self>) -> impl IntoElement + use<> {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(div().font_weight(FontWeight::BOLD).child("Presets:"))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(Self::render_preset_button("Low (0.1)".to_string(), 0.1, cx))
                    .child(Self::render_preset_button(
                        "Medium (0.3)".to_string(),
                        0.3,
                        cx,
                    ))
                    .child(Self::render_preset_button(
                        "High (0.5)".to_string(),
                        0.5,
                        cx,
                    ))
                    .child(Self::render_preset_button(
                        "Very High (0.7)".to_string(),
                        0.7,
                        cx,
                    )),
            )
    }

    /// Build the threshold toggle and, while thresholding is on, the threshold value control.
    fn render_controls_section(
        &self,
        state: &SobelState,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(Self::render_threshold_toggle(state, cx))
            .when(state.use_threshold, |el| {
                el.children(self.threshold_control.clone())
            })
    }
}

impl FrontendMessageHandler for SobelView {
    type State = SobelState;

    /// Return the shared snapshot of this tool’s backend state.
    fn state_arc(&self) -> Arc<RwLock<Self::State>> {
        self.state.clone()
    }

    /// Return the shared tool connection and instance metadata.
    fn base(&self) -> &crate::tools::ToolBase {
        &self.base
    }

    /// Return mutable access to the tool connection and subscription state.
    fn base_mut(&mut self) -> &mut crate::tools::ToolBase {
        &mut self.base
    }

    /// Extract this tool’s settings from a backend state update.
    fn extract_state(tool_state: ToolState) -> Option<Self::State> {
        match tool_state {
            ToolState::SobelState(s) => Some(s),
            _ => None,
        }
    }

    /// Synchronize local controls with the latest backend settings.
    fn on_state_changed(&mut self, new_state: &SobelState, cx: &mut Context<Self>) {
        if let Some(ref ctrl) = self.threshold_control {
            ctrl.update(cx, |c, cx| {
                c.set_value(new_state.threshold_value);
                cx.notify();
            });
        }
    }
}

impl Render for SobelView {
    /// Build the sobel view and its interaction handlers.
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = match self.state.read() {
            Ok(state) => state.clone(),
            Err(e) => {
                eprintln!("Failed to read state for rendering: {e}");
                return div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .bg(theme::WINDOW_BG)
                    .w_full()
                    .text_sm()
                    .p_4()
                    .text_color(theme::TEXT)
                    .child("Error: Unable to read sobel state");
            }
        };

        div()
            .track_focus(&self.focus_handle(cx))
            .flex()
            .flex_col()
            .gap_3()
            .bg(theme::WINDOW_BG)
            .w_full()
            .text_sm()
            .p_4()
            .text_color(theme::TEXT)
            .on_mouse_down(gpui::MouseButton::Left, {
                cx.listener(
                    move |this: &mut Self,
                          _event: &MouseDownEvent,
                          window: &mut Window,
                          cx: &mut Context<Self>| {
                        this.base.select();
                        this.focus_handle(cx).focus(window, cx);
                    },
                )
            })
            .child(self.render_controls_section(&state, cx))
            .when(state.use_threshold, |el| {
                el.child(Self::render_presets_section(cx))
            })
    }
}

impl ToolFrontend for SobelView {
    /// Connect the view’s subscriptions and event handlers.
    fn initialize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.base.connect() {
            return;
        }
        // Create and initialize ValueControl component
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let threshold_control = cx.new(|cx| {
            ValueControl::new(
                format!("{:.3}", state.threshold_value),
                state.threshold_value,
                ValueControlConfig {
                    label: "Threshold".to_string(),
                    step: 0.001,
                    id: "threshold".to_string(),
                    min: 0.0,
                    max: 1.0,
                },
                cx,
            )
        });

        cx.subscribe(
            &threshold_control,
            |this, _control, event: &ValueControlEvent, _cx| {
                if event.id == "threshold" {
                    this.adjust_threshold(event.value);
                }
            },
        )
        .detach();

        self.threshold_control = Some(threshold_control);

        self.process_messages(window, cx);
    }
}
