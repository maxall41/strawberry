use std::{collections::HashMap, sync::Arc};

use super::{
    base::{ToolBase, ToolEvents},
    cache::ToolCache,
};
use crate::{impl_tool_backend_basics, utils::binary_image::BinaryImageWrapper};
use async_trait::async_trait;
use image::RgbaImage;
use lutz::{Pixel, lutz};
use strawberry_types::{
    AnnotationLayer, AnnotationRecords, BackendToolType, CountAnnotations, CountData, CounterState,
    ImageAnnotations, ImageCollection, PerPosition, PipelineData, PlaneProgressExt,
    ReportPlaneProgress, Shape, StageImages, ToolBackend, ToolId, ToolInput, ToolState,
};

const DETECTION_TYPE: u16 = 1;

pub struct Counter {
    state: CounterState,
    base: ToolBase,
    cache: ToolCache<CounterState>,
}

/// Find the centroid and size of each connected foreground component in a plane.
fn detect_blob_centroids(image: &RgbaImage) -> anyhow::Result<Vec<CountData>> {
    let binary = BinaryImageWrapper::new(image, 128);
    lutz::<BinaryImageWrapper, Vec<Pixel>>(binary)
        .filter(|pixels| !pixels.is_empty())
        .map(|pixels| {
            let sum_x: u64 = pixels.iter().map(|pixel| u64::from(pixel.x)).sum();
            let sum_y: u64 = pixels.iter().map(|pixel| u64::from(pixel.y)).sum();
            let count = u64::try_from(pixels.len())?;
            Ok(CountData {
                position: (
                    sum_x.checked_div(count).unwrap_or_default(),
                    sum_y.checked_div(count).unwrap_or_default(),
                ),
                size: u16::try_from(count).unwrap_or(u16::MAX),
            })
        })
        .collect()
}

#[async_trait]
impl ToolBackend for Counter {
    impl_tool_backend_basics!(Counter);

    /// Return the persisted settings for this Counter instance.
    fn get_state(&self) -> ToolState {
        ToolState::CounterState(self.state.clone())
    }

    /// Identify this stage to the pipeline manager.
    fn iam(&self) -> BackendToolType {
        BackendToolType::Counter
    }

    /// Measure the selected input channels and retain their unchanged image planes.
    async fn process_stage_images(
        &mut self,
        images: ImageCollection,
        report_planes: ReportPlaneProgress,
    ) -> anyhow::Result<StageImages> {
        let mut detected = PerPosition::<HashMap<u16, Vec<CountData>>>::default();
        let planes = images.get_shape().coordinates().zip(images.planes());
        for (coordinates, plane) in planes.report_progress(report_planes) {
            let counts = detect_blob_centroids(plane)?;
            if !counts.is_empty() {
                detected
                    .get_position_mut(coordinates.position())
                    .entry(DETECTION_TYPE)
                    .or_default()
                    .extend(counts);
            }
        }
        Ok(StageImages {
            images,
            derived: ImageAnnotations {
                detections: Some(Arc::new(CountAnnotations {
                    counts: detected,
                    names: HashMap::from([(DETECTION_TYPE, "Detections".into())]),
                    visibility: HashMap::new(),
                })),
            },
        })
    }

    /// Contribute the measurement from this stage run to the forward annotation stream.
    fn process_annotations(
        &self,
        data: &mut PipelineData,
        id: ToolId,
        _input: Shape,
        derived: &ImageAnnotations,
    ) {
        let Some(detections) = derived.detections.as_deref() else {
            return;
        };
        data.annotations.push(AnnotationLayer::new(
            id,
            AnnotationRecords::Counts(detections.clone()),
        ));
    }

    /// Accept tool input without modifying this automatic stage.
    fn handle_input(&mut self, _message: ToolInput) -> anyhow::Result<()> {
        Ok(())
    }
}

impl Counter {
    /// Create a disabled Counter with an empty measurement cache.
    #[must_use]
    pub fn new(events: ToolEvents) -> Self {
        let state = CounterState::default();
        let cache = ToolCache::new(&state);
        Self {
            state,
            base: ToolBase::new(events),
            cache,
        }
    }
}
