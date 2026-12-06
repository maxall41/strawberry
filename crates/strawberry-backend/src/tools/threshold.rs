use crate::tools::base::ToolEvents;
use anyhow::Result;
use std::sync::Arc;

use crate::impl_tool_backend_basics;
use crate::tools::base::ToolBase;
use crate::tools::cache::ToolCache;
use strawberry_processing::{GpuImageProcessor, threshold::GpuThreshold};

use async_trait::async_trait;
use strawberry_types::{
    BackendToolType, ImageCollection, PipelineObjectMessage, PlaneProgressExt, PlaneResults,
    ReportPlaneProgress, StageOutput, ThresholdMessage, ThresholdState, ToolBackend, ToolInput,
    ToolState,
};

pub struct Threshold {
    pub state: ThresholdState,
    pub base: ToolBase,
    pub cache: ToolCache<ThresholdState>,
    processor: GpuThreshold,
}

#[async_trait]
impl ToolBackend for Threshold {
    impl_tool_backend_basics!(Threshold);

    /// Return a snapshot of the tool settings for subscribers.
    fn get_state(&self) -> ToolState {
        ToolState::ThresholdState(self.state.clone())
    }

    /// Return the backend tool kind for this instance.
    fn iam(&self) -> BackendToolType {
        BackendToolType::Threshold
    }

    /// Apply the configured thresholding method to every input plane.
    async fn process(
        &mut self,
        mut images: ImageCollection,
        report_planes: ReportPlaneProgress,
    ) -> anyhow::Result<StageOutput> {
        if self.state.auto_threshold {
            for image in images.planes_mut().report_progress(report_planes) {
                *image = Arc::new(
                    self.processor
                        .apply_auto_threshold(image, self.state.auto_method)
                        .await?,
                );
            }
            return Ok(StageOutput::new(images));
        }
        let inputs: Vec<_> = images.planes().cloned().collect();
        let mut results = PlaneResults::new(images.planes_mut(), report_planes);
        self.processor
            .apply_threshold_to_planes(&inputs, self.state.threshold_value, |image| {
                results.store(image);
            })
            .await?;
        results.finish()?;
        Ok(StageOutput::new(images))
    }

    /// Apply tool commands and canvas input to this instance.
    fn handle_input(&mut self, message: ToolInput) -> anyhow::Result<()> {
        if let ToolInput::Message(PipelineObjectMessage::ThresholdMessage(threshold)) = message {
            match threshold {
                ThresholdMessage::SetThresholdValue(value) => {
                    self.state.threshold_value = value;
                }
                ThresholdMessage::SetAutoThreshold(enabled) => {
                    self.state.auto_threshold = enabled;
                }
                ThresholdMessage::SetAutoMethod(method) => {
                    self.state.auto_method = method;
                }
            }
        }

        Ok(())
    }
}

impl Threshold {
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(
        events: ToolEvents,
        gpu_image_processor: Arc<GpuImageProcessor>,
    ) -> Result<Self> {
        let state = ThresholdState {
            is_enabled: false,
            threshold_value: 128,
            ..ThresholdState::default()
        };
        Ok(Self {
            state: state.clone(),
            base: ToolBase::new(events),
            cache: ToolCache::new(&state),
            processor: GpuThreshold::new(gpu_image_processor).await?,
        })
    }
}
