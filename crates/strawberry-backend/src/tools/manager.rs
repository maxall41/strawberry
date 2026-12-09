use super::{
    Compositor, Contrast, Counter, Decomposer, DifferenceOfGaussians, GaussianBlur, Grayscale,
    LocalMaxima, Morphology, ObjectSizeFilter, RollingBall, Sobel, Threshold, Watershed, ZStack,
    automatic_segmentation::AutomaticSegmentation, base::ToolEvents,
};
use crate::utils::pipeline_io::{self, SavedTool};
use anyhow::{Context as _, anyhow, ensure};
use indexmap::IndexMap;
use std::{
    collections::{HashMap, HashSet},
    mem,
    path::Path,
    sync::Arc,
};
use strawberry_processing::GpuImageProcessor;
use strawberry_types::{
    BackendToolType, ChannelCaching, ChannelHandling, ChannelSelection, ChannelSet, InputGeometry,
    PendingProcessing, PipelineObjectMessage, PipelineState, Position, ToolBackend, ToolChannels,
    ToolId, ToolResetNotice, ToolState, ToolSummary, get_tool_instance_labels,
};
use tokio::sync::watch;

/// What a stage does when its tool's selected channels are missing from its input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChannelLossPolicy {
    /// Deselect the missing channels and warn about them, as the GUI does.
    #[default]
    Deselect,
    /// Fail the stage of an enabled tool, so a batch never runs without a channel it selects.
    Reject,
}

/// How a tool instance takes part in channel selection, fixed by its kind.
pub enum InstanceChannels {
    /// The tool receives every channel and has no selection.
    WholeInput,
    /// The pipeline gives the tool only its selected channels, cached as `caching` says.
    Selected {
        channels: ToolChannels,
        caching: ChannelCaching,
    },
}

impl InstanceChannels {
    /// Start a new instance of `kind`, with every channel selected if it takes a selection.
    fn for_kind(kind: &BackendToolType) -> Self {
        match kind.get_channel_handling() {
            ChannelHandling::WholeInput => Self::WholeInput,
            ChannelHandling::Selected(caching) => Self::Selected {
                channels: ToolChannels::default(),
                caching,
            },
        }
    }

    /// Return the channel selection, or `None` for a kind that takes none.
    #[must_use]
    pub const fn get_tool_channels(&self) -> Option<&ToolChannels> {
        match self {
            Self::WholeInput => None,
            Self::Selected { channels, .. } => Some(channels),
        }
    }

    /// Return the channel selection for editing, or `None` for a kind that takes none.
    pub const fn get_tool_channels_mut(&mut self) -> Option<&mut ToolChannels> {
        match self {
            Self::WholeInput => None,
            Self::Selected { channels, .. } => Some(channels),
        }
    }
}

/// A pipeline edit that can change the image input of downstream tools.
pub enum GuardedMutation {
    RemoveTool(ToolId),
    MoveTool {
        id: ToolId,
        before: Option<ToolId>,
    },
    SetEnabled {
        id: ToolId,
        enabled: bool,
    },
    ToggleToolChannel {
        id: ToolId,
        channel: usize,
    },
    ToolMessage {
        id: ToolId,
        message: PipelineObjectMessage,
    },
}

impl GuardedMutation {
    /// Return the tool directly targeted by this edit.
    #[must_use]
    pub const fn get_target_tool(&self) -> ToolId {
        match *self {
            Self::RemoveTool(id)
            | Self::MoveTool { id, .. }
            | Self::SetEnabled { id, .. }
            | Self::ToggleToolChannel { id, .. }
            | Self::ToolMessage { id, .. } => id,
        }
    }
}

/// A downstream tool whose state must be reset before applying a guarded edit.
pub struct AffectedTool {
    pub id: ToolId,
    pub notice: ToolResetNotice,
}

/// A guarded pipeline edit awaiting user confirmation before resetting affected tools.
pub struct PendingInputChange {
    pub id: u64,
    pub mutation: GuardedMutation,
    pub affected_ids: HashSet<ToolId>,
}

/// Source and destination indices for reordering a tool in the stack.
struct MoveSpan {
    from: usize,
    to: usize,
}

pub struct ToolInstance {
    pub(crate) backend: Box<dyn ToolBackend>,
    tool_state_sender: watch::Sender<ToolState>,
    pub(crate) channels: InstanceChannels,
    pub(crate) newly_lost_channels: ChannelSet,
    input_geometry: Option<InputGeometry>,
}
impl ToolInstance {
    /// Return the grid and stack shape this stage received in the last successful pass.
    #[must_use]
    pub const fn get_input_geometry(&self) -> Option<InputGeometry> {
        self.input_geometry
    }
    /// Record the grid and stack shape this stage received in the last successful pass.
    pub const fn set_input_geometry(&mut self, geometry: Option<InputGeometry>) {
        self.input_geometry = geometry;
    }
    /// Subscribe to the latest state of this tool instance.
    #[must_use]
    pub fn subscribe_state(&self) -> watch::Receiver<ToolState> {
        self.tool_state_sender.subscribe()
    }
    /// Return and clear the selected channels lost since the last lost-channel warning.
    pub fn take_newly_lost_channels(&mut self) -> ChannelSet {
        mem::take(&mut self.newly_lost_channels)
    }
    /// Select or deselect one input channel, discarding a deselected channel's cached result at
    /// once, even while the tool is disabled.
    ///
    /// # Errors
    /// Returns an error if the kind takes no channel selection, the input's channels are
    /// unknown, or the input lacks `channel`.
    pub fn toggle_channel(&mut self, channel: usize) -> anyhow::Result<()> {
        let channels = self
            .channels
            .get_tool_channels_mut()
            .with_context(|| format!("{} takes no channel selection", self.backend.iam()))?;
        channels.toggle_channel(channel)?;
        self.backend
            .retain_cached_channels(&channels.get_processed_channels());
        Ok(())
    }
    /// Return whether the tool has at least one selected channel (or takes the whole input).
    #[must_use]
    pub fn has_selected_channels(&self) -> bool {
        self.channels
            .get_tool_channels()
            .is_none_or(|channels| !channels.get_selection().is_empty())
    }
    /// Return whether toggling `channel` is currently valid for this tool.
    #[must_use]
    pub fn can_toggle_channel(&self, channel: usize) -> bool {
        self.channels
            .get_tool_channels()
            .is_some_and(|channels| channels.clone().toggle_channel(channel).is_ok())
    }
    /// Return whether the pipeline runs this tool: it is enabled and selects some channel.
    #[must_use]
    pub fn is_active_stage(&self) -> bool {
        self.backend.is_enabled() && self.has_selected_channels()
    }
    /// Return whether this stage is active and modifies the images passed downstream.
    #[must_use]
    pub fn is_active_image_stage(&self) -> bool {
        self.is_active_stage() && self.backend.modifies_downstream_images()
    }
    /// Force-publish the current state so cancelled frontend controls snap back.
    pub fn republish_state(&self) {
        self.tool_state_sender
            .send_replace(self.backend.get_state());
    }
    /// Replace the channel selection with one read from a pipeline archive, where `None` means
    /// every channel.
    ///
    /// # Errors
    /// Returns an error if channels are saved for a kind that takes no channel selection.
    pub fn load_channel_selection(&mut self, saved: Option<ChannelSet>) -> anyhow::Result<()> {
        match &mut self.channels {
            InstanceChannels::Selected { channels, .. } => {
                *channels = ToolChannels::new(ChannelSelection::from_saved(saved));
            }
            InstanceChannels::WholeInput => ensure!(
                saved.is_none(),
                "{} takes no channel selection",
                self.backend.iam()
            ),
        }
        Ok(())
    }
    /// Return the channels to save in a pipeline archive, or `None` for every channel.
    #[must_use]
    pub fn get_saved_channels(&self) -> Option<&ChannelSet> {
        self.channels
            .get_tool_channels()
            .and_then(|channels| channels.get_selection().get_saved_channels())
    }
    /// Forget the input's channel count until the next pass reaches this tool.
    pub const fn reset_input_channel_count(&mut self) {
        if let Some(channels) = self.channels.get_tool_channels_mut() {
            channels.reset_input_channel_count();
        }
    }
}
impl std::ops::Deref for ToolInstance {
    type Target = dyn ToolBackend;
    /// Borrow the wrapped tool backend.
    fn deref(&self) -> &Self::Target {
        self.backend.as_ref()
    }
}
impl std::ops::DerefMut for ToolInstance {
    /// Borrow the wrapped tool backend mutably.
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.backend.as_mut()
    }
}

pub struct ToolManager {
    pub tools: IndexMap<ToolId, ToolInstance>,
    pub selected_tool: Option<ToolId>,
    /// Latest ordered tools, enablement, and selection for pipeline subscribers.
    pipeline_state_sender: watch::Sender<PipelineState>,
    gpu: Arc<GpuImageProcessor>,
    next_tool_id: u64,
    processing_order: Vec<ToolId>,
    /// How stages treat selected channels missing from their input; batch runs reject them.
    pub(crate) channel_loss: ChannelLossPolicy,
}
impl ToolManager {
    /// Create an empty tool manager sharing the supplied GPU processor.
    #[must_use]
    pub fn new(gpu: Arc<GpuImageProcessor>) -> Self {
        Self {
            tools: IndexMap::new(),
            selected_tool: None,
            pipeline_state_sender: watch::channel(PipelineState::default()).0,
            gpu,
            next_tool_id: 1,
            processing_order: vec![],
            channel_loss: ChannelLossPolicy::default(),
        }
    }
    /// Record the stage input geometries observed during the last successful pass.
    pub fn apply_stage_input_geometries(&mut self, geometries: &HashMap<ToolId, InputGeometry>) {
        for (id, tool) in &mut self.tools {
            tool.set_input_geometry(geometries.get(id).copied());
        }
    }
    /// Forget every tool's recorded input geometry when the loaded image collection changes.
    pub fn clear_stage_input_geometries(&mut self) {
        for tool in self.tools.values_mut() {
            tool.set_input_geometry(None);
        }
    }
    /// Subscribe to ordered tool summaries and the selected instance.
    #[must_use]
    pub fn subscribe_pipeline_state(&self) -> watch::Receiver<PipelineState> {
        self.pipeline_state_sender.subscribe()
    }
    /// Allocate a unique tool identity or report exhaustion.
    fn allocate_id(&mut self) -> anyhow::Result<ToolId> {
        let id = ToolId(self.next_tool_id);
        self.next_tool_id = self
            .next_tool_id
            .checked_add(1)
            .ok_or_else(|| anyhow!("Tool IDs exhausted"))?;
        Ok(id)
    }
    /// Construct a detached tool instance editing `position`; construction has no externally
    /// visible side effects.
    async fn create(
        &self,
        kind: &BackendToolType,
        position: Position,
    ) -> anyhow::Result<ToolInstance> {
        let events = ToolEvents::default();
        let gpu = self.gpu.clone();
        let mut backend: Box<dyn ToolBackend> = match kind {
            BackendToolType::AutomaticSegmentation => {
                Box::new(AutomaticSegmentation::new(events, gpu).await?)
            }
            BackendToolType::Compositor => Box::new(Compositor::new(events, gpu).await?),
            BackendToolType::Contrast => Box::new(Contrast::new(events, gpu).await?),
            BackendToolType::Counter => Box::new(Counter::new(events)),
            BackendToolType::Decomposer => Box::new(Decomposer::new(events, gpu).await?),
            BackendToolType::DifferenceOfGaussians => {
                Box::new(DifferenceOfGaussians::new(events, gpu).await?)
            }
            BackendToolType::GaussianBlur => Box::new(GaussianBlur::new(events, gpu).await?),
            BackendToolType::Grayscale => Box::new(Grayscale::new(events, gpu).await?),
            BackendToolType::LocalMaxima => Box::new(LocalMaxima::new(events, gpu).await?),
            BackendToolType::Morphology => Box::new(Morphology::new(events, gpu).await?),
            BackendToolType::ObjectSizeFilter => Box::new(ObjectSizeFilter::new(events)),
            BackendToolType::RollingBall => Box::new(RollingBall::new(events, gpu).await?),
            BackendToolType::Sobel => Box::new(Sobel::new(events, gpu).await?),
            BackendToolType::Threshold => Box::new(Threshold::new(events, gpu).await?),
            BackendToolType::Watershed => Box::new(Watershed::new(events, gpu).await?),
            BackendToolType::ZStack => Box::new(ZStack::new(events, gpu).await?),
        };
        backend.select_position(position);
        let tool_state_sender = watch::channel(backend.get_state()).0;
        Ok(ToolInstance {
            backend,
            tool_state_sender,
            channels: InstanceChannels::for_kind(kind),
            newly_lost_channels: ChannelSet::default(),
            input_geometry: None,
        })
    }
    /// Create, enable, and select a new tool instance editing the viewed `position`.
    ///
    /// # Errors
    /// Returns an error if GPU initialization fails or the tool ID space is exhausted.
    pub async fn add_tool(
        &mut self,
        kind: &BackendToolType,
        position: Position,
    ) -> anyhow::Result<ToolId> {
        let mut tool = self.create(kind, position).await?;
        tool.set_enabled(true);
        tool.tool_state_sender.send_replace(tool.get_state());
        let id = self.allocate_id()?;
        self.tools.insert(id, tool);
        self.select(Some(id));
        Ok(id)
    }
    /// Select an existing tool and cancel the previous selection's interaction.
    pub fn select(&mut self, id: Option<ToolId>) {
        if id.is_some_and(|id| !self.tools.contains_key(&id)) {
            return;
        }
        if id != self.selected_tool {
            if let Some(tool) = self.selected_tool.and_then(|id| self.tools.get_mut(&id)) {
                tool.cancel_interaction();
            }
            self.selected_tool = id;
        }
    }
    /// Select the position every tool edits, cancelling gestures begun on another position.
    pub fn select_position(&mut self, position: Position) {
        for tool in self.tools.values_mut() {
            tool.cancel_interaction();
            tool.select_position(position);
        }
    }
    /// Remove a tool instance and clear its selection when needed.
    pub fn remove_tool(&mut self, id: ToolId) {
        if self.selected_tool == Some(id) {
            self.select(None);
        }
        self.tools.shift_remove(&id);
    }
    /// Resolve the current and target stack indices for moving `id` before `before`.
    fn resolve_move_span(&self, id: ToolId, before: Option<ToolId>) -> Option<MoveSpan> {
        let from = self.tools.get_index_of(&id)?;
        let to = match before {
            Some(before) => {
                let index = self.tools.get_index_of(&before)?;
                if from < index {
                    index.saturating_sub(1)
                } else {
                    index
                }
            }
            None => self.tools.len().saturating_sub(1),
        };
        (from != to).then_some(MoveSpan { from, to })
    }
    /// Move a tool and return the first affected stack index if its position changed.
    pub fn move_tool(&mut self, id: ToolId, before: Option<ToolId>) -> Option<usize> {
        let span = self.resolve_move_span(id, before)?;
        self.tools.move_index(span.from, span.to);
        Some(span.from.min(span.to))
    }
    /// Collect downstream tools after `index` that report an input-change impact.
    fn collect_downstream_impacts(&self, index: usize) -> Vec<AffectedTool> {
        let labels = self.get_tool_labels();
        self.tools
            .iter()
            .zip(labels)
            .skip(index.saturating_add(1))
            .filter_map(|((&id, tool), label)| {
                let impact = tool.get_input_change_impact()?;
                Some(AffectedTool {
                    id,
                    notice: ToolResetNotice { label, impact },
                })
            })
            .collect()
    }
    /// Return the ordered active image-modifying tools strictly before `target` in `order`.
    fn collect_upstream_image_stages(&self, order: &[ToolId], target: ToolId) -> Vec<ToolId> {
        order
            .iter()
            .copied()
            .take_while(|&id| id != target)
            .filter(|id| {
                self.tools
                    .get(id)
                    .is_some_and(ToolInstance::is_active_image_stage)
            })
            .collect()
    }
    /// Identify tools whose input-dependent state will be discarded by applying `mutation`.
    pub fn find_input_change_impacts(&mut self, mutation: &GuardedMutation) -> Vec<AffectedTool> {
        match mutation {
            GuardedMutation::RemoveTool(id) => {
                let Some((index, _, tool)) = self.tools.get_full(id) else {
                    return Vec::new();
                };
                if !tool.is_active_image_stage() {
                    return Vec::new();
                }
                self.collect_downstream_impacts(index)
            }
            GuardedMutation::SetEnabled { id, enabled } => {
                let Some((index, _, tool)) = self.tools.get_full(id) else {
                    return Vec::new();
                };
                if tool.is_enabled() == *enabled
                    || !tool.has_selected_channels()
                    || !tool.modifies_downstream_images()
                {
                    return Vec::new();
                }
                self.collect_downstream_impacts(index)
            }
            GuardedMutation::ToggleToolChannel { id, channel } => {
                let Some((index, _, tool)) = self.tools.get_full(id) else {
                    return Vec::new();
                };
                if !tool.is_enabled()
                    || !tool.modifies_downstream_images()
                    || !tool.can_toggle_channel(*channel)
                {
                    return Vec::new();
                }
                self.collect_downstream_impacts(index)
            }
            GuardedMutation::ToolMessage { id, message } => {
                let Some(index) = self.tools.get_index_of(id) else {
                    return Vec::new();
                };
                let downstream = self.collect_downstream_impacts(index);
                if downstream.is_empty() {
                    return Vec::new();
                }
                let Some(tool) = self.tools.get_mut(id) else {
                    return Vec::new();
                };
                if !tool.is_active_stage()
                    || !tool.preview_message_affects_downstream_images(message)
                {
                    return Vec::new();
                }
                downstream
            }
            GuardedMutation::MoveTool { id, before } => {
                let Some(span) = self.resolve_move_span(*id, *before) else {
                    return Vec::new();
                };
                let original_order: Vec<ToolId> = self.tools.keys().copied().collect();
                let mut reordered = original_order.clone();
                let moved = reordered.remove(span.from);
                reordered.insert(span.to, moved);
                let labels = self.get_tool_labels();
                self.tools
                    .iter()
                    .zip(labels)
                    .filter_map(|((&tool_id, tool), label)| {
                        let impact = tool.get_input_change_impact()?;
                        let before_stages =
                            self.collect_upstream_image_stages(&original_order, tool_id);
                        let after_stages = self.collect_upstream_image_stages(&reordered, tool_id);
                        (before_stages != after_stages).then_some(AffectedTool {
                            id: tool_id,
                            notice: ToolResetNotice { label, impact },
                        })
                    })
                    .collect()
            }
        }
    }
    /// Toggle one input channel of a tool, returning its stack index when the change needs
    /// processing because the tool is enabled.
    ///
    /// # Errors
    /// Returns an error if the tool takes no channel selection or cannot select `channel`.
    pub fn toggle_channel(&mut self, id: ToolId, channel: usize) -> anyhow::Result<Option<usize>> {
        let Some((index, _, tool)) = self.tools.get_full_mut(&id) else {
            return Ok(None);
        };
        tool.toggle_channel(channel)?;
        Ok(tool.is_enabled().then_some(index))
    }
    /// Return the name the sidebar shows for each tool, in stack order, so messages identify
    /// repeated kinds the same way it does.
    #[must_use]
    pub fn get_tool_labels(&self) -> Vec<String> {
        let kinds: Vec<_> = self.tools.values().map(|tool| tool.iam()).collect();
        get_tool_instance_labels(&kinds)
    }
    /// Clear a tool's warning about selected channels its input no longer has.
    pub fn dismiss_lost_channels(&mut self, id: ToolId) {
        if let Some(channels) = self
            .tools
            .get_mut(&id)
            .and_then(|tool| tool.channels.get_tool_channels_mut())
        {
            channels.dismiss_lost_channels();
        }
    }
    /// Request processing from the first changed enabled tool position.
    pub fn reconcile(&mut self, pending: &mut PendingProcessing) {
        let current: Vec<_> = self
            .tools
            .iter()
            .enumerate()
            .filter(|(_, (_, tool))| tool.is_enabled())
            .map(|(index, (id, _))| (index, *id))
            .collect();
        let common = self
            .processing_order
            .iter()
            .zip(&current)
            .take_while(|(old, (_, id))| *old == id)
            .count();
        if common < self.processing_order.len() || common < current.len() {
            pending.request_processing(
                current
                    .get(common)
                    .map_or(self.tools.len(), |(index, _)| *index),
            );
        }
        self.processing_order = current.into_iter().map(|(_, id)| id).collect();
    }
    /// Publish changed tool snapshots and pipeline summaries to subscribers.
    pub fn publish(&mut self) -> bool {
        let mut changed = false;
        for tool in self.tools.values_mut() {
            let state = tool.get_state();
            changed |= tool.tool_state_sender.send_if_modified(|previous| {
                if *previous == state {
                    false
                } else {
                    *previous = state;
                    true
                }
            });
        }
        let state = PipelineState {
            selected_tool: self.selected_tool,
            tools: self
                .tools
                .iter()
                .map(|(id, tool)| ToolSummary {
                    id: *id,
                    kind: tool.iam(),
                    is_enabled: tool.is_enabled(),
                    channels: tool.channels.get_tool_channels().cloned(),
                })
                .collect(),
        };
        changed |= self.pipeline_state_sender.send_if_modified(|previous| {
            if *previous == state {
                false
            } else {
                *previous = state;
                true
            }
        });
        changed
    }
    /// Save tool settings, assets, and channel selections to a pipeline archive.
    ///
    /// # Errors
    /// Returns an error if tool assets cannot be serialized or the archive cannot be written.
    pub fn save_pipeline(&self, path: &Path) -> anyhow::Result<()> {
        let entries = self
            .tools
            .values()
            .map(|tool| {
                Ok(SavedTool {
                    state: tool.get_state(),
                    assets: tool.pipeline_assets()?,
                    channels: tool.get_saved_channels().cloned(),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        pipeline_io::save(path, &entries)
    }
    /// Replace the pipeline with validated tool instances from an archive, editing the viewed
    /// `position`. Batch runs (`cli`) then reject selected channels their images lack.
    ///
    /// # Errors
    /// Returns an error if the archive, settings, or assets cannot be loaded or
    /// validated, or if the tool ID space is exhausted.
    pub async fn load_pipeline(
        &mut self,
        path: &Path,
        cli: bool,
        position: Position,
    ) -> anyhow::Result<()> {
        let mut candidate = IndexMap::new();
        for entry in pipeline_io::load(path)? {
            let kind = entry.kind()?;
            let mut tool = self.create(&kind, position).await?;
            tool.load_persisted_state(entry.state, &entry.assets, cli)?;
            tool.load_channel_selection(entry.channels)?;
            // Loading replaces runtime-only state, including the position selection.
            tool.select_position(position);
            tool.get_state().validate()?;
            tool.cancel_interaction();
            tool.tool_state_sender.send_replace(tool.get_state());
            let id = self.allocate_id()?;
            candidate.insert(id, tool);
        }
        self.select(None);
        self.tools = candidate;
        self.channel_loss = if cli {
            ChannelLossPolicy::Reject
        } else {
            ChannelLossPolicy::Deselect
        };
        Ok(())
    }
}
