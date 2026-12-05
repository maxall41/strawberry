use std::path::Path;

use anyhow::{Result, anyhow};
use num_traits::ToPrimitive;
use strawberry_types::{
    AnnotationLayer, AnnotationRecords, CounterMode, CounterState, NerveTracerState, Position,
    RgbaColor, Shape,
    consts::CIRCLE_COLORS,
    overlay::{CircleStyle, OverlayCollection, OverlayElement, ToolOverlay},
};

use super::{
    counter::io::export_counter_to_xml_file, nervetracer::io::export_nervetracer_to_xml_file,
};

/// Serialize the final layer for the captured tile in its existing XML format.
pub fn export_layer(
    layer: &AnnotationLayer,
    shape: Shape,
    tile: Position,
    path: &Path,
) -> Result<()> {
    match layer.get_records() {
        AnnotationRecords::Counts(layer) => {
            let mut counts = layer.counts.clone();
            counts.select(tile);
            let state = CounterState {
                counts,
                shape,
                mode: layer.mode,
                count_type_names: layer.names.clone(),
                active_count_type: layer.active_type,
                ..CounterState::default()
            };
            export_counter_to_xml_file(&state, path).map_err(|e| anyhow!("{e}"))
        }
        AnnotationRecords::Traces(traces) => {
            let mut traces = traces.clone();
            traces.select(tile);
            let state = NerveTracerState {
                traces,
                shape,
                ..NerveTracerState::default()
            };
            export_nervetracer_to_xml_file(&state, path, None, None).map_err(|e| anyhow!("{e}"))
        }
    }
}

/// Render the committed annotations at the viewed position.
pub fn render_layers(layers: &[AnnotationLayer], position: Position) -> OverlayCollection {
    let mut overlays = OverlayCollection::new();
    for layer in layers {
        let (z_order, elements) = match layer.get_records() {
            AnnotationRecords::Counts(layer) => {
                let mut elements = Vec::new();
                if let Some(counts) = layer.counts.get_position(position) {
                    for (&kind, markers) in &counts.manual {
                        if layer.visibility.get(&kind) == Some(&false) {
                            continue;
                        }
                        let index = usize::from(kind)
                            .checked_rem(CIRCLE_COLORS.len())
                            .unwrap_or_default();
                        if let Some(&color) = CIRCLE_COLORS.get(index) {
                            elements.extend(
                                markers
                                    .iter()
                                    .filter_map(|marker| render_count(marker.position, color)),
                            );
                        }
                    }
                    if layer.mode == CounterMode::Auto
                        && let Some(&color) = CIRCLE_COLORS.first()
                    {
                        elements.extend(
                            counts
                                .auto
                                .iter()
                                .filter_map(|marker| render_count(marker.position, color)),
                        );
                    }
                }
                (100, elements)
            }
            AnnotationRecords::Traces(traces) => {
                let mut elements = Vec::new();
                if let Some(traces) = traces.get_position(position) {
                    let committed = traces.paths.iter().flatten().filter_map(|segment| {
                        render_segment(segment, RgbaColor::new(0, 200, 255, 255))
                    });
                    let draft = traces.current_path_segments.iter().filter_map(|segment| {
                        render_segment(segment, RgbaColor::new(255, 200, 0, 255))
                    });
                    elements.extend(committed.chain(draft));
                }
                (50, elements)
            }
        };
        if !elements.is_empty() {
            overlays.overlays.push(ToolOverlay {
                tool_id: layer.id.producer,
                z_order,
                elements,
            });
        }
    }
    overlays.overlays.sort_by_key(|overlay| overlay.z_order);
    overlays
}

/// Draw one pixel-space count as a circle.
pub fn render_count((x, y): (u64, u64), color: RgbaColor) -> Option<OverlayElement> {
    Some(OverlayElement::Circle {
        x: x.to_f32()?,
        y: y.to_f32()?,
        radius: 10.0 / 3.0,
        color,
        style: CircleStyle::Border { width: 0.7 },
    })
}

/// Align integer trace coordinates to the centers of the rendered pixels.
pub fn pixel_center((x, y): (u64, u64)) -> Option<(f32, f32)> {
    Some((x.to_f32()? + 0.5, y.to_f32()? + 0.5))
}

/// Draw a trace segment at pixel centers.
fn render_segment(segment: &[(u64, u64)], color: RgbaColor) -> Option<OverlayElement> {
    let points: Vec<_> = segment
        .iter()
        .copied()
        .map(pixel_center)
        .collect::<Option<_>>()?;
    (points.len() >= 2).then_some(OverlayElement::Polyline {
        points,
        color,
        stroke_width: 2.0,
    })
}
