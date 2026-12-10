use gpui::{AnyElement, IntoElement, ParentElement, Styled, div, px};

use super::super::updater::{AutoUpdateStatus, CheckOrigin, OpenReleasePage, RestartToUpdate};
use super::button::{Button, ButtonVariant};
use super::icon::{Icon, render_spinner};
use super::theme;

/// Render the compact toolbar status or action button for the current updater state.
pub fn render_update_status(status: &AutoUpdateStatus) -> Option<AnyElement> {
    match status {
        AutoUpdateStatus::Idle
        | AutoUpdateStatus::Checking {
            origin: CheckOrigin::Background,
        } => None,
        AutoUpdateStatus::Checking {
            origin: CheckOrigin::Manual,
        } => Some(render_progress_chip("Checking…")),
        AutoUpdateStatus::Downloading { progress, .. } => {
            let label = progress.map_or_else(
                || "Updating…".to_owned(),
                |fraction| format!("Updating {:.0}%", (fraction * 100.0).clamp(0.0, 100.0)),
            );
            Some(render_progress_chip(label))
        }
        AutoUpdateStatus::Installing { version } => {
            Some(render_progress_chip(format!("Installing v{version}…")))
        }
        AutoUpdateStatus::Updated { version } => Some(
            Button::new("restart-to-update")
                .variant(ButtonVariant::Primary)
                .compact()
                .child(Icon::restart())
                .label("Restart to update")
                .tooltip_text(format!("Restart Strawberry to apply v{version}"))
                .on_click(|_, window, cx| {
                    window.dispatch_action(Box::new(RestartToUpdate), cx);
                })
                .into_any_element(),
        ),
        AutoUpdateStatus::Available { version, .. } => Some(
            Button::new("open-release-update")
                .variant(ButtonVariant::Secondary)
                .compact()
                .child(Icon::external_link())
                .label(format!("Update v{version}"))
                .tooltip_text(format!("Download v{version} on GitHub"))
                .on_click(|_, window, cx| {
                    window.dispatch_action(Box::new(OpenReleasePage), cx);
                })
                .into_any_element(),
        ),
    }
}

/// Build a muted spinning status indicator for in-progress update checks, downloads, or installs.
fn render_progress_chip(label: impl Into<String>) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap_1p5()
        .px_2()
        .h(px(26.))
        .rounded_md()
        .text_xs()
        .text_color(theme::TEXT_MUTED)
        .child(render_spinner(
            "updater-progress-spinner",
            12.,
            theme::TEXT_MUTED,
        ))
        .child(label.into())
        .into_any_element()
}
