use gpui::{AnyElement, FontWeight, Keystroke, div, prelude::*, px};

use super::{generic_picker::picker_surface, theme};
use crate::shortcuts::{NextKey, get_pending_group};

/// Build one overlay row: the key to press and what it does or which group it opens.
fn render_next_key(next: &NextKey) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_2()
        .h(px(24.))
        .child(
            div()
                .flex_none()
                .min_w(px(36.))
                .px_1()
                .rounded_sm()
                .bg(theme::SURFACE_DEEP)
                .text_center()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .child(next.key.clone()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_xs()
                .child(next.label.clone()),
        )
}

/// Build the overlay listing the keys that can continue a pending sequence, or `None` when no
/// sequence is pending.
pub fn render_pending_shortcuts(pending: &[Keystroke]) -> Option<AnyElement> {
    let group = get_pending_group(pending)?;
    if group.next.is_empty() {
        return None;
    }
    let sequence = pending
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .pb_1()
        .mb_1()
        .border_b_1()
        .border_color(theme::BORDER_MUTED)
        .text_xs()
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .child(group.label.clone()),
        )
        .child(div().text_color(theme::TEXT_MUTED).child(sequence));
    Some(
        div()
            .absolute()
            .bottom(px(16.))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                picker_surface()
                    .w(px(280.))
                    .p_2()
                    .child(header)
                    .children(group.next.iter().map(render_next_key)),
            )
            .into_any_element(),
    )
}
