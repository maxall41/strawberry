use super::RgbaColor;

pub const CIRCLE_COLORS: [RgbaColor; 5] = [
    RgbaColor::new(51, 187, 238, 255),
    RgbaColor::new(238, 119, 51, 255),
    RgbaColor::new(204, 51, 17, 255),
    RgbaColor::new(238, 51, 119, 255),
    RgbaColor::new(38, 255, 0, 255),
];

/// Return the repeatable display color for a count type ID.
#[must_use]
pub fn get_count_type_color(type_id: u16) -> RgbaColor {
    let index = usize::from(type_id.saturating_sub(1))
        .checked_rem(CIRCLE_COLORS.len())
        .unwrap_or_default();
    CIRCLE_COLORS
        .get(index)
        .copied()
        .unwrap_or(RgbaColor::WHITE)
}
