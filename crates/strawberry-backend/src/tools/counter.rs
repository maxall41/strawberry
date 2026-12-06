use std::{collections::HashMap, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use image::RgbaImage;
use lutz::{Pixel, lutz};
use strawberry_types::{
    AnnotationLayer, AnnotationRecords, BackendToolType, CountAnnotations, CountData, CountType,
    CounterState, ImageCollection, InputGeometry, PerPosition, PipelineData, PlaneProgressExt,
    ReportPlaneProgress, StageOutput, ToolBackend, ToolId, ToolInput, ToolState,
};

use super::{
    super::{impl_tool_backend_basics, utils::binary_image::BinaryImageWrapper},
    base::{ToolBase, ToolEvents},
    cache::ToolCache,
};

const DETECTION_TYPE: u16 = 1;

pub struct Counter {
    state: CounterState,
    base: ToolBase,
    cache: ToolCache<CounterState>,
}

/// Find the centroid and size of each connected foreground component in a plane.
fn detect_blob_centroids(image: &RgbaImage) -> Result<Vec<CountData>> {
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

    /// Report that counting only emits annotations and passes images through unchanged.
    fn modifies_downstream_images(&self) -> bool {
        false
    }

    /// Measure the selected input channels and retain their unchanged image planes.
    async fn process(
        &mut self,
        images: ImageCollection,
        report_planes: ReportPlaneProgress,
    ) -> Result<StageOutput> {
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
        Ok(StageOutput::with_annotations(
            images,
            AnnotationRecords::Counts(CountAnnotations {
                counts: detected,
                types: HashMap::from([(DETECTION_TYPE, CountType::new("Detections"))]),
            }),
        ))
    }

    /// Contribute the measurement from this stage run to the forward annotation stream.
    fn process_annotations(
        &self,
        data: &mut PipelineData,
        id: ToolId,
        _input: InputGeometry,
        derived: Option<Arc<AnnotationRecords>>,
    ) {
        if let Some(records) = derived {
            data.annotations.push(AnnotationLayer::new(id, records));
        }
    }

    /// Accept tool input without modifying this automatic stage.
    fn handle_input(&mut self, _message: ToolInput) -> Result<()> {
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
