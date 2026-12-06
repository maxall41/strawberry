use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use strawberry_processing::{GpuImageProcessor, z_stack::ZStackProcessor};
use strawberry_types::{
    AnnotationGrid, AnnotationRecords, BackendToolType, Dimension, ImageCollection, InputGeometry,
    PipelineData, PipelineObjectMessage, PlaneProgress, Position, ReportPlaneProgress, StageOutput,
    ToolBackend, ToolId, ToolInput, ToolState, ZStackMessage, ZStackState,
};

use super::{
    base::{ToolBase, ToolEvents},
    cache::ToolCache,
};
use crate::impl_tool_backend_basics;

pub struct ZStack {
    state: ZStackState,
    base: ToolBase,
    cache: ToolCache<ZStackState>,
    processor: ZStackProcessor,
}

impl ZStack {
    /// Create the tool with its default settings and initialize the projection shader.
    ///
    /// # Errors
    /// Returns an error if the projection shader cannot be initialized.
    pub async fn new(events: ToolEvents, gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        let state = ZStackState::default();
        Ok(Self {
            cache: ToolCache::new(&state),
            state,
            base: ToolBase::new(events),
            processor: ZStackProcessor::new(gpu).await?,
        })
    }
}

#[async_trait]
impl ToolBackend for ZStack {
    impl_tool_backend_basics!(ZStack);

    /// Return the settings shown in the tool panel and saved in the pipeline.
    fn get_state(&self) -> ToolState {
        ToolState::ZStackState(self.state.clone())
    }

    /// Identify the Z Stack tool instance.
    fn iam(&self) -> BackendToolType {
        BackendToolType::ZStack
    }

    /// Project the Z axis independently at each channel, time point, and tile.
    async fn process(
        &mut self,
        mut images: ImageCollection,
        mut report_planes: ReportPlaneProgress,
    ) -> Result<StageOutput> {
        if images.get_shape().z <= 1 {
            return Ok(StageOutput::new(images));
        }

        let lanes = images.get_lanes(Dimension::Z);
        let total = lanes.len();
        let mut projected = Vec::with_capacity(total);
        report_planes(PlaneProgress {
            completed: 0,
            total,
        });
        self.processor
            .project_lanes(&lanes, self.state.method, |projection| {
                projected.push(vec![Arc::new(projection)]);
                report_planes(PlaneProgress {
                    completed: projected.len(),
                    total,
                });
            })
            .await?;
        images.replace_lanes(Dimension::Z, projected)?;
        Ok(StageOutput::new(images))
    }

    /// Flatten every incoming annotation layer when this stage collapses its depth.
    fn process_annotations(
        &self,
        data: &mut PipelineData,
        _: ToolId,
        input: InputGeometry,
        _: Option<Arc<AnnotationRecords>>,
    ) {
        if input.shape.z > data.images.get_shape().z {
            data.grid = AnnotationGrid::ZProjection;
            data.map_annotations(|p| Position { z: 0, ..p });
        }
    }

    /// Set the method used by the next projection.
    fn handle_input(&mut self, input: ToolInput) -> Result<()> {
        if let ToolInput::Message(PipelineObjectMessage::ZStackMessage(ZStackMessage::SetMethod(
            method,
        ))) = input
        {
            self.state.method = method;
        }
        Ok(())
    }
}
