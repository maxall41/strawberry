use std::time::Duration;

use gpui::{
    App, Context, Div, Entity, FontWeight, IntoElement, ParentElement, Render, Styled, Task,
    Window, div, px, relative,
};
use num_traits::ToPrimitive;
use strawberry_types::FeedbackLevel;

use super::{Button, ButtonVariant, icon::Icon, theme};

pub struct FeedbackModal {
    pub message: String,
    pub level: FeedbackLevel,
    pub progress: f32,
    pub marked_for_deletion: bool,
    /// The running countdown; replacing or dropping the task cancels it.
    auto_close: Option<Task<()>>,
}

impl FeedbackModal {
    /// Create `FeedbackModal` with its initial state and configuration.
    pub const fn new(message: String, level: FeedbackLevel) -> Self {
        Self {
            message,
            level,
            progress: 1.0,
            marked_for_deletion: false,
            auto_close: None,
        }
    }

    /// Show a new message in this notification and restart its countdown.
    pub fn restart(&mut self, message: String, cx: &mut Context<Self>) {
        self.message = message;
        self.progress = 1.0;
        self.enable_auto_close(cx);
        cx.notify();
    }

    /// Schedule this notification to close automatically, replacing any running countdown.
    pub fn enable_auto_close(&mut self, cx: &Context<Self>) {
        self.auto_close = Some(cx.spawn(async move |this, cx| {
            let total_duration = Duration::from_millis(3000);
            let update_interval = Duration::from_millis(16);
            let total_steps = total_duration
                .as_nanos()
                .checked_div(update_interval.as_nanos())
                .unwrap_or_default();

            // A zero interval or a duration shorter than one update skips the fade.
            if let Some(total_steps_f32) = total_steps.to_f32().filter(|steps| *steps > 0.0) {
                for step in 0..=total_steps {
                    let Some(step_f32) = step.to_f32() else {
                        break;
                    };
                    let progress = 1.0 - (step_f32 / total_steps_f32);

                    this.update(cx, |this, cx| {
                        this.progress = progress;
                        cx.notify();
                    })
                    .ok();

                    if step < total_steps {
                        cx.background_executor().timer(update_interval).await;
                    }
                }
            }

            this.update(cx, |this, cx| {
                this.marked_for_deletion = true;
                cx.notify();
            })
            .ok();
        }));
    }
}

impl Render for FeedbackModal {
    /// Build the feedback view and its interaction handlers.
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bar_color = match self.level {
            FeedbackLevel::Success => theme::SUCCESS,
            FeedbackLevel::Warning => theme::WARNING,
            FeedbackLevel::Error => theme::DANGER,
        };
        div()
            .w_80()
            .flex()
            .flex_col()
            .bg(theme::SURFACE)
            .text_color(theme::TEXT)
            .rounded_lg()
            .shadow_xl()
            .border_1()
            .border_color(theme::BORDER_MUTED)
            .child(
                div()
                    .mt_2()
                    .mx_2()
                    .h(px(4.))
                    .bg(theme::SURFACE_DEEP)
                    .rounded_full()
                    .child(
                        div()
                            .h_full()
                            .bg(bar_color)
                            .rounded_full()
                            .w(relative(self.progress)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .p_4()
                    .child(
                        div()
                            .min_w_0()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(self.message.clone()),
                    )
                    .child(
                        Button::new("feedback-render")
                            .variant(ButtonVariant::Ghost)
                            .flex_shrink_0()
                            .icon(Icon::x().size(16.), "Dismiss notification")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.marked_for_deletion = true;
                                cx.notify();
                            })),
                    ),
            )
    }
}

/// Build the column of unfinished toasts anchored to the bottom-right corner of the area it
/// overlays, oldest at the bottom; each toast takes the height its message needs.
pub fn render_toast_stack(toasts: &[Entity<FeedbackModal>], cx: &App) -> Div {
    div()
        .absolute()
        .bottom_9()
        .right_9()
        .flex()
        .flex_col_reverse()
        .gap_2()
        .children(
            toasts
                .iter()
                .filter(|toast| !toast.read(cx).marked_for_deletion)
                .cloned(),
        )
}
