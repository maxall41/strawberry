use num_traits::ToPrimitive;
use strawberry_types::{
    AnnotationDetails, AnnotationLayerKey, AnnotationLayerSummary, AnnotationLayerTarget,
    AnnotationRecords, AnnotationSnapshot, CountTypeSummary, Position, RgbaColor,
    get_count_type_color,
    overlay::{CircleStyle, OverlayElement},
};

use super::{AnnotationContext, AnnotationEditor, has_drafts, has_records};

impl AnnotationEditor {
    /// Build a coherent panel and overlay snapshot for the displayed plane.
    pub(crate) fn snapshot(&self, context: &AnnotationContext<'_>) -> AnnotationSnapshot {
        let grid = context.target.grid;
        let layers: Vec<_> = self
            .layers
            .iter()
            .filter(|(_, layer)| layer.grid == grid)
            .map(|(&id, layer)| AnnotationLayerSummary {
                target: AnnotationLayerTarget {
                    layer: AnnotationLayerKey::Manual(id),
                    revision: layer.revision,
                },
                name: layer.name.clone(),
                kind: layer.records.kind(),
                visible: layer.visible,
                has_records: has_records(&layer.records),
                has_drafts: has_drafts(&layer.records),
            })
            .chain(
                context
                    .generated
                    .iter()
                    .map(|layer| AnnotationLayerSummary {
                        target: AnnotationLayerTarget {
                            layer: AnnotationLayerKey::Generated(layer.id),
                            revision: context.target.process_revision,
                        },
                        name: context.get_generated_name(layer.id).to_owned(),
                        kind: layer.id.kind,
                        visible: !self.hidden_generated.contains(&layer.id),
                        has_records: has_records(layer.get_records()),
                        has_drafts: false,
                    }),
            )
            .collect();
        let selected = self
            .selection
            .get(&grid)
            .and_then(|key| layers.iter().find(|summary| summary.target.layer == *key))
            .or_else(|| layers.first())
            .map(|summary| summary.target);
        let details = selected.and_then(|target| self.get_details(target, context));
        let overlays = self.render_overlays(context, &layers, selected);
        AnnotationSnapshot {
            layers,
            selected,
            details,
            mode: self.mode,
            load_confirmation: self.load_confirmation(context.target.load_generation),
            overlays,
        }
    }

    /// Return the selected layer's current records and review cursor.
    fn get_details(
        &self,
        target: AnnotationLayerTarget,
        context: &AnnotationContext<'_>,
    ) -> Option<AnnotationDetails> {
        let (_, records) = self.get_records(target, context).ok()?;
        let position = context.position();
        Some(match records {
            AnnotationRecords::Counts(layer) => {
                let mut types: Vec<_> = layer
                    .names
                    .iter()
                    .map(|(&id, name)| CountTypeSummary {
                        id,
                        name: name.clone(),
                        visible: layer.visibility.get(&id).copied().unwrap_or(true),
                    })
                    .collect();
                types.sort_by_key(|group| group.id);
                let active_type = self.get_active_type(target.layer, layer);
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
        context: &AnnotationContext<'_>,
        layers: &[AnnotationLayerSummary],
        selected: Option<AnnotationLayerTarget>,
    ) -> Vec<OverlayElement> {
        let mut elements = Vec::new();
        let mut highlight = None;
        let position = context.position();
        for layer in layers.iter().filter(|layer| layer.visible) {
            let Ok((_, records)) = self.get_records(layer.target, context) else {
                continue;
            };
            draw_records(&mut elements, records, position);
            if selected == Some(layer.target)
                && let AnnotationRecords::Counts(counts) = records
                && let Some(type_id) = self.get_active_type(layer.target.layer, counts)
                && counts.visibility.get(&type_id) != Some(&false)
                && let Some(index) = self.get_review_index(layer.target, position, type_id)
                && let Some(marker) = counts
                    .counts
                    .get_position(position)
                    .and_then(|groups| groups.get(&type_id))
                    .and_then(|markers| markers.get(index))
            {
                highlight = render_count(marker.position, get_count_type_color(type_id), true);
            }
        }
        elements.extend(highlight);
        if let Some(anchor) = &self.first_point
            && anchor.target == context.target
            && let Some((x, y)) = pixel_center(anchor.point)
        {
            elements.push(OverlayElement::Point {
                x,
                y,
                radius: 4.0,
                color: RgbaColor::new(255, 200, 0, 255),
            });
        }
        if let Some(lasso) = &self.lasso
            && lasso.target == context.target
        {
            elements.extend(render_segment(
                &lasso.points,
                RgbaColor::new(255, 100, 100, 255),
            ));
        }
        elements
    }
}

/// Draw one layer's records at the requested position.
fn draw_records(
    elements: &mut Vec<OverlayElement>,
    records: &AnnotationRecords,
    position: Position,
) {
    match records {
        AnnotationRecords::Counts(counts) => {
            if let Some(groups) = counts.counts.get_position(position) {
                for (&type_id, markers) in groups {
                    if counts.visibility.get(&type_id) == Some(&false) {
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
fn pixel_center((x, y): (u64, u64)) -> Option<(f32, f32)> {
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
