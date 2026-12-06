use num_traits::ToPrimitive;
use strawberry_types::{
    AnnotationDetails, AnnotationLayerSummary, AnnotationLayerTarget, AnnotationRecords,
    AnnotationSnapshot, CountTypeSummary, GeneratedLayerTarget, ManualLayerTarget, Position,
    RgbaColor, SelectedAnnotationLayer, get_count_type_color,
    overlay::{CircleStyle, OverlayElement},
};

use super::{
    ActiveInput, AnnotationContext, AnnotationEditor, editor::get_markers, has_drafts, has_records,
};

/// Pixel-center coordinates in floating-point image space.
#[derive(Clone, Copy)]
struct PixelCenter {
    x: f32,
    y: f32,
}

impl AnnotationEditor {
    /// Build a coherent panel and overlay snapshot for the displayed plane.
    pub(crate) fn build_snapshot(&self, context: &AnnotationContext) -> AnnotationSnapshot {
        let grid = context.target.grid;
        let layers: Vec<_> = self
            .layers
            .iter()
            .filter(|(_, layer)| layer.grid == grid)
            .map(|(&id, layer)| AnnotationLayerSummary {
                target: AnnotationLayerTarget::Manual(ManualLayerTarget {
                    id,
                    revision: layer.revision,
                }),
                name: layer.name.clone(),
                kind: layer.records.get_kind(),
                visible: layer.visible,
                has_records: has_records(&layer.records),
                has_drafts: has_drafts(&layer.records),
            })
            .chain(context.generated.iter().map(|layer| {
                let id = layer.get_id();
                AnnotationLayerSummary {
                    target: AnnotationLayerTarget::Generated(GeneratedLayerTarget {
                        id,
                        revision: context.target.process_revision,
                    }),
                    name: context.get_generated_name(id).to_owned(),
                    kind: id.kind,
                    visible: !self.hidden_generated.contains(&id),
                    has_records: has_records(layer.get_records()),
                    has_drafts: false,
                }
            }))
            .collect();
        let selected_target = self
            .selection
            .get(&grid)
            .and_then(|key| {
                layers
                    .iter()
                    .find(|summary| summary.target.get_key() == *key)
            })
            .or_else(|| layers.first())
            .map(|summary| summary.target);
        let selected = selected_target.and_then(|target| {
            let details = self.get_details(target, context)?;
            Some(SelectedAnnotationLayer { target, details })
        });
        let overlays = self.render_overlays(context, &layers, selected_target);
        AnnotationSnapshot {
            layers,
            selected,
            mode: self.mode,
            load_confirmation: self.get_load_confirmation(context.target.load_generation),
            overlays,
        }
    }

    /// Return the selected layer's current records and review cursor.
    fn get_details(
        &self,
        target: AnnotationLayerTarget,
        context: &AnnotationContext,
    ) -> Option<AnnotationDetails> {
        let (_, records) = self.get_records(target, context).ok()?;
        let position = context.get_position();
        Some(match records {
            AnnotationRecords::Counts(layer) => {
                let mut types: Vec<_> = layer
                    .types
                    .iter()
                    .map(|(&id, kind)| CountTypeSummary {
                        id,
                        name: kind.name.clone(),
                        visible: kind.visible,
                    })
                    .collect();
                types.sort_by_key(|group| group.id);
                let active_type = self.get_active_type(target.get_key(), layer);
                let review_index = active_type
                    .and_then(|type_id| self.get_review_index(target, position, type_id));
                AnnotationDetails::Counts {
                    types,
                    active_type,
                    counts: layer
                        .counts
                        .get_position(position)
                        .cloned()
                        .unwrap_or_default(),
                    review_index,
                }
            }
            AnnotationRecords::Traces(traces) => AnnotationDetails::Traces(
                traces.get_position(position).cloned().unwrap_or_default(),
            ),
        })
    }

    /// Render visible layers, then draw review and gesture highlights above them.
    fn render_overlays(
        &self,
        context: &AnnotationContext,
        layers: &[AnnotationLayerSummary],
        selected: Option<AnnotationLayerTarget>,
    ) -> Vec<OverlayElement> {
        let mut elements = Vec::new();
        let mut highlight = None;
        let position = context.get_position();
        for layer in layers.iter().filter(|layer| layer.visible) {
            let Ok((_, records)) = self.get_records(layer.target, context) else {
                continue;
            };
            draw_records(&mut elements, records, position);
            if selected == Some(layer.target)
                && let AnnotationRecords::Counts(counts) = records
                && let Some(type_id) = self.get_active_type(layer.target.get_key(), counts)
                && counts.is_type_visible(type_id)
                && let Some(index) = self.get_review_index(layer.target, position, type_id)
                && let Some(marker) = get_markers(counts, position, type_id).get(index)
            {
                highlight = render_count(marker.position, get_count_type_color(type_id), true);
            }
        }
        elements.extend(highlight);
        match &self.active_input {
            Some(ActiveInput::TraceAnchor(anchor))
                if anchor.target == context.target
                    && let Some(center) = get_pixel_center(anchor.point) =>
            {
                elements.push(OverlayElement::Point {
                    x: center.x,
                    y: center.y,
                    radius: 4.0,
                    color: RgbaColor::new(255, 200, 0, 255),
                });
            }
            Some(ActiveInput::Lasso(lasso)) if lasso.target == context.target => {
                elements.extend(render_segment(
                    &lasso.points,
                    RgbaColor::new(255, 100, 100, 255),
                ));
            }
            _ => {}
        }
        elements
    }
}

/// Draw one layer's records at the requested position in deterministic order.
fn draw_records(
    elements: &mut Vec<OverlayElement>,
    records: &AnnotationRecords,
    position: Position,
) {
    match records {
        AnnotationRecords::Counts(counts) => {
            if let Some(groups) = counts.counts.get_position(position) {
                let mut ordered: Vec<_> = groups.iter().collect();
                ordered.sort_unstable_by_key(|&(&type_id, _)| type_id);
                for (&type_id, markers) in ordered {
                    if !counts.is_type_visible(type_id) {
                        continue;
                    }
                    let color = get_count_type_color(type_id);
                    elements.extend(
                        markers
                            .iter()
                            .filter_map(|marker| render_count(marker.position, color, false)),
                    );
                }
            }
        }
        AnnotationRecords::Traces(traces) => {
            if let Some(traces) = traces.get_position(position) {
                let committed = traces.paths.iter().flatten().filter_map(|segment| {
                    render_segment(segment, RgbaColor::new(0, 200, 255, 255))
                });
                let drafts = traces.current_path_segments.iter().filter_map(|segment| {
                    render_segment(segment, RgbaColor::new(255, 200, 0, 255))
                });
                elements.extend(committed.chain(drafts));
            }
        }
    }
}

/// Draw one pixel-space marker or its selected outline.
fn render_count((x, y): (u64, u64), color: RgbaColor, selected: bool) -> Option<OverlayElement> {
    Some(OverlayElement::Circle {
        x: x.to_f32()?,
        y: y.to_f32()?,
        radius: 10.0 / 3.0,
        color,
        style: if selected {
            CircleStyle::Selected { width: 1.5 }
        } else {
            CircleStyle::Border { width: 0.7 }
        },
    })
}

/// Convert integer trace coordinates to centers of the rendered pixels.
fn get_pixel_center((x, y): (u64, u64)) -> Option<PixelCenter> {
    Some(PixelCenter {
        x: x.to_f32()? + 0.5,
        y: y.to_f32()? + 0.5,
    })
}

/// Draw a trace segment at pixel centers.
fn render_segment(segment: &[(u64, u64)], color: RgbaColor) -> Option<OverlayElement> {
    let points: Vec<_> = segment
        .iter()
        .copied()
        .map(|point| get_pixel_center(point).map(|center| (center.x, center.y)))
        .collect::<Option<_>>()?;
    (points.len() >= 2).then_some(OverlayElement::Polyline {
        points,
        color,
        stroke_width: 2.0,
    })
}
