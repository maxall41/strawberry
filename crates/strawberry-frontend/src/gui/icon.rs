use std::f32::consts::TAU;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt, ElementId, IntoElement, Rgba, SharedString, Transformation, div,
    prelude::*, px, radians, svg,
};

use super::theme;

/// Build the embedded asset path for an icon file.
pub fn asset_path(name: &str) -> String {
    format!("icons/{name}")
}

/// Render a continuously rotating spinner icon with a stable animation ID.
pub fn render_spinner(id: impl Into<ElementId>, size: f32, color: Rgba) -> impl IntoElement {
    svg()
        .path(asset_path("spinner.svg"))
        .size(px(size))
        .text_color(color)
        .with_animation(
            id,
            Animation::new(Duration::from_millis(800)).repeat(),
            |el, delta| el.with_transformation(Transformation::rotate(radians(delta * TAU))),
        )
}

pub struct Icon {
    path: SharedString,
    size: f32,
    color: Rgba,
}

impl Icon {
    /// Create `Icon` with its initial state and configuration.
    pub fn new(path: impl Into<SharedString>) -> Self {
        Self {
            path: path.into(),
            size: 16f32,
            color: theme::TEXT,
        }
    }

    /// Set the icon’s displayed size.
    pub const fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }

    /// Set the icon’s displayed color.
    pub const fn color(mut self, color: Rgba) -> Self {
        self.color = color;
        self
    }

    /// Create an icon from a named bundled asset.
    fn from_asset(name: &str) -> Self {
        Self::new(asset_path(name))
    }

    /// Create the ordinary canvas pointer icon.
    pub fn cursor() -> Self {
        Self::from_asset("cursor.svg")
    }

    /// Create the count placement icon.
    pub fn place_count() -> Self {
        Self::from_asset("map_pin.svg")
    }

    /// Create the single-count deletion icon.
    pub fn delete_count() -> Self {
        Self::from_asset("eraser.svg")
    }

    /// Create the lasso count deletion icon.
    pub fn lasso_counts() -> Self {
        Self::from_asset("lasso.svg")
    }

    /// Create the smart trace icon.
    pub fn smart_trace() -> Self {
        Self::from_asset("path.svg")
    }

    /// Create the visible-state eye icon.
    pub fn eye_open() -> Self {
        Self::from_asset("eye_open.svg")
    }

    /// Create the hidden-state eye icon.
    pub fn eye_closed() -> Self {
        Self::from_asset("eye_closed.svg")
    }

    /// Create the close icon.
    pub fn x() -> Self {
        Self::from_asset("x.svg").size(12.)
    }

    /// Create the add icon.
    pub fn plus() -> Self {
        Self::from_asset("plus.svg").size(12.)
    }

    /// Create the subtract icon.
    pub fn minus() -> Self {
        Self::from_asset("minus.svg").size(12.)
    }

    /// Create the warning icon, which marks out-of-date results.
    pub fn warning() -> Self {
        Self::from_asset("warning.svg").size(12.)
    }

    /// Create the code icon, which marks script controls.
    pub fn code() -> Self {
        Self::from_asset("code.svg").size(14.)
    }

    /// Create the restart icon, which marks ready-to-apply updates.
    pub fn restart() -> Self {
        Self::from_asset("arrow_clockwise.svg").size(14.)
    }

    /// Create the external link icon, which marks browser-opened releases.
    pub fn external_link() -> Self {
        Self::from_asset("arrow_square_out.svg").size(14.)
    }

    /// Create the expanded or collapsed disclosure icon.
    pub fn disclosure(expanded: bool) -> Self {
        Self::from_asset(if expanded {
            "caret_down.svg"
        } else {
            "caret_right.svg"
        })
    }
}

impl IntoElement for Icon {
    type Element = gpui::Div;

    /// Convert this component into its GPUI element.
    fn into_element(self) -> Self::Element {
        div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(self.size))
            .child(svg().path(self.path).text_color(self.color).size_full())
    }
}

impl RenderOnce for Icon {
    /// Build the icon view and its interaction handlers.
    fn render(self, _window: &mut gpui::Window, _cx: &mut gpui::App) -> impl IntoElement {
        self.into_element()
    }
}
