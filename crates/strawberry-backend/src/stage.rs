use anyhow::Result;
use strawberry_processing::GpuImageProcessor;
use strawberry_types::{
    CacheSlot, ChannelCaching, ChannelSet, FrontendMessage, ImageCollection, PipelineProgress,
    ReportPlaneProgress, StageImages, ToolChannels,
};
use tokio::sync::broadcast;

use crate::tools::manager::{ChannelLossPolicy, InstanceChannels, ToolInstance};

/// Reports the stages of one processing pass. The total is counted before the pass, so it is
/// corrected when a counted stage turns out to be bypassed, which only its input can reveal.
pub struct PassProgress {
    sender: broadcast::Sender<FrontendMessage>,
    total: usize,
    last: Option<PipelineProgress>,
}

impl PassProgress {
    /// Start reporting a pass expected to run `total` stages.
    pub const fn new(sender: broadcast::Sender<FrontendMessage>, total: usize) -> Self {
        Self {
            sender,
            total,
            last: None,
        }
    }

    /// Announce that the zero-based `stage` named `name` started processing, and return the
    /// callback its tool reports plane progress through.
    pub fn start_stage(&mut self, stage: usize, name: &str) -> ReportPlaneProgress {
        let progress = PipelineProgress {
            stage,
            total: self.total,
            name: name.to_owned(),
            planes: None,
        };
        let _ = self
            .sender
            .send(FrontendMessage::PipelineProgress(progress.clone()));
        let sender = self.sender.clone();
        let template = progress.clone();
        self.last = Some(progress);
        Box::new(move |planes| {
            let _ = sender.send(FrontendMessage::PipelineProgress(PipelineProgress {
                planes: Some(planes),
                ..template.clone()
            }));
        })
    }

    /// Drop a stage counted in the total that was bypassed, re-sending the latest progress so the
    /// shown total stays reachable even when no later stage reports.
    pub fn uncount_bypassed_stage(&mut self) {
        self.total = self.total.saturating_sub(1);
        if let Some(last) = &mut self.last {
            last.total = self.total;
            last.planes = None;
            let _ = self
                .sender
                .send(FrontendMessage::PipelineProgress(last.clone()));
        }
    }
}

/// The images a tool is given for one stage, with what the pipeline needs to look up the
/// tool's cache and merge its result back.
pub enum StageInput {
    /// Every channel, for kinds that take no channel selection; the result replaces the
    /// collection, so it may change the channel count.
    Whole(ImageCollection),
    /// Selected channels; `channels` names the input channel each lane of `images` came from.
    Selected {
        channels: ChannelSet,
        images: ImageCollection,
        caching: ChannelCaching,
    },
}

impl StageInput {
    /// Return the images the tool processes.
    const fn get_images(&self) -> &ImageCollection {
        match self {
            Self::Whole(images) | Self::Selected { images, .. } => images,
        }
    }

    /// Return whether the tool is given no channels, which bypasses it.
    fn selects_no_channels(&self) -> bool {
        match self {
            Self::Whole(_) => false,
            Self::Selected { channels, .. } => channels.is_empty(),
        }
    }

    /// Merge the tool's output for this input into `target`, or replace `target` outright for
    /// whole-input kinds.
    fn merge_output(
        &self,
        mut target: ImageCollection,
        output: &ImageCollection,
    ) -> Result<ImageCollection> {
        match self {
            Self::Whole(_) => Ok(output.clone()),
            Self::Selected { channels, .. } => {
                target.replace_channels(channels, output)?;
                Ok(target)
            }
        }
    }
}

/// The result of checking a tool's cache for one stage.
pub enum CacheLookup {
    /// The stage's finished output, so the tool does not run.
    Hit(StageImages),
    /// Some or all of the output is missing. The tool processes `work`, and its result merges
    /// into `merge_target`: the full collection with any cached channels already merged in.
    Miss {
        merge_target: ImageCollection,
        work: StageInput,
    },
}

impl ToolInstance {
    /// Reconcile the channel selection with this pass's input and return the part of `images`
    /// the tool processes, or `None` when the stage is bypassed. Preparing a stage again for the
    /// same input changes nothing.
    ///
    /// # Errors
    /// Returns an error if `policy` rejects a selected channel the input lacks.
    pub fn prepare_stage_input(
        &mut self,
        images: &ImageCollection,
        policy: ChannelLossPolicy,
    ) -> Result<Option<StageInput>> {
        let shape = images.get_shape();
        let is_enabled = self.backend.is_enabled();
        let input = match &mut self.channels {
            InstanceChannels::Selected { channels, caching } => {
                channels.record_input_channel_count(shape.c);
                match policy {
                    ChannelLossPolicy::Deselect => self
                        .newly_lost_channels
                        .extend(channels.deselect_missing_channels().iter()),
                    ChannelLossPolicy::Reject if is_enabled => {
                        channels.ensure_channels_in_input()?;
                    }
                    // A disabled tool cannot spoil the output, so it never fails a batch.
                    ChannelLossPolicy::Reject => {}
                }
                let processed = channels.get_processed_channels();
                self.backend.retain_cached_channels(&processed);
                StageInput::Selected {
                    images: images.select_channels(&processed)?,
                    channels: processed,
                    caching: *caching,
                }
            }
            InstanceChannels::WholeInput => StageInput::Whole(images.clone()),
        };
        if is_enabled && !input.selects_no_channels() {
            return Ok(Some(input));
        }
        self.reconcile_bypassed_stage(&input, images)?;
        Ok(None)
    }

    /// Let a bypassed tool drop what it retains for each cache slot whose input changed.
    fn reconcile_bypassed_stage(
        &mut self,
        input: &StageInput,
        images: &ImageCollection,
    ) -> Result<()> {
        match input {
            StageInput::Selected {
                channels,
                caching: ChannelCaching::Separately,
                ..
            } => {
                for channel in channels.iter() {
                    let channel_input = images.select_channels(&ChannelSet::single(channel))?;
                    self.backend
                        .reconcile_bypassed_input(CacheSlot::Channel(channel), &channel_input);
                }
            }
            StageInput::Whole(work) | StageInput::Selected { images: work, .. } => {
                self.backend
                    .reconcile_bypassed_input(CacheSlot::Together, work);
            }
        }
        Ok(())
    }

    /// Check the tool's cache for the stage's output, merging cached results into a copy of
    /// `images`; on a miss, return what still needs processing.
    ///
    /// # Errors
    /// Returns an error if cached results cannot be merged into `images`.
    pub fn look_up_cached_stage(
        &self,
        input: StageInput,
        images: &ImageCollection,
    ) -> Result<CacheLookup> {
        if let StageInput::Selected {
            channels,
            caching: ChannelCaching::Separately,
            ..
        } = &input
        {
            return self.look_up_cached_channels(channels, images);
        }
        let merge_target = images.clone();
        Ok(
            match self
                .backend
                .valid_cached_output(CacheSlot::Together, input.get_images())
            {
                Some(mut output) => {
                    output.images = input.merge_output(merge_target, &output.images)?;
                    CacheLookup::Hit(output)
                }
                None => CacheLookup::Miss {
                    merge_target,
                    work: input,
                },
            },
        )
    }

    /// Look up each selected channel in its own cache slot, merging the hits into a copy of
    /// `images` and gathering the misses into one batch of work.
    fn look_up_cached_channels(
        &self,
        channels: &ChannelSet,
        images: &ImageCollection,
    ) -> Result<CacheLookup> {
        let mut merge_target = images.clone();
        let mut missing = ChannelSet::default();
        for channel in channels.iter() {
            let single = ChannelSet::single(channel);
            let channel_input = images.select_channels(&single)?;
            match self
                .backend
                .valid_cached_output(CacheSlot::Channel(channel), &channel_input)
            {
                Some(output) => merge_target.replace_channels(&single, &output.images)?,
                None => missing.extend([channel]),
            }
        }
        if missing.is_empty() {
            return Ok(CacheLookup::Hit(StageImages::new(merge_target)));
        }
        let work = StageInput::Selected {
            images: images.select_channels(&missing)?,
            channels: missing,
            caching: ChannelCaching::Separately,
        };
        Ok(CacheLookup::Miss { merge_target, work })
    }

    /// Run the tool on the work a cache lookup left, cache the result, and return
    /// `merge_target` with the result merged in.
    ///
    /// # Errors
    /// Returns an error if processing fails, the GPU device is lost, or processing changes the
    /// number of selected channels.
    pub async fn process_missed_stage(
        &mut self,
        work: StageInput,
        merge_target: ImageCollection,
        report: ReportPlaneProgress,
        gpu: &GpuImageProcessor,
    ) -> Result<StageImages> {
        self.discard_replaced_cache_entries(&work);
        let result = self
            .backend
            .process_stage_images(work.get_images().clone(), report)
            .await;
        self.backend.acknowledge_processed_state();
        let output = result?;
        // Output computed on a device that was lost may be invalid, so it must not be cached.
        gpu.ensure_device_availability("Complete pipeline stage")?;
        // Merging first checks the output's shape before any of it is cached.
        let merged = work.merge_output(merge_target, &output.images)?;
        let derived = output.derived.clone();
        self.store_stage_output(&work, output)?;
        Ok(StageImages {
            images: merged,
            derived,
        })
    }

    /// Drop the cache entries a run replaces, keeping those of channels that hit, so a failed
    /// run leaves no stale entry behind.
    fn discard_replaced_cache_entries(&mut self, work: &StageInput) {
        match work {
            StageInput::Selected {
                channels,
                caching: ChannelCaching::Separately,
                ..
            } => {
                let hits: ChannelSet = self
                    .channels
                    .get_tool_channels()
                    .map_or_default(ToolChannels::get_processed_channels)
                    .iter()
                    .filter(|&channel| !channels.contains(channel))
                    .collect();
                self.backend.retain_cached_channels(&hits);
            }
            StageInput::Whole(_) | StageInput::Selected { .. } => self.backend.invalidate_cache(),
        }
    }

    /// Cache a run's output, splitting it into one entry per channel for tools that cache
    /// channels separately.
    fn store_stage_output(&mut self, work: &StageInput, output: StageImages) -> Result<()> {
        match work {
            StageInput::Selected {
                channels,
                images,
                caching: ChannelCaching::Separately,
            } => {
                // Each entry keeps the planes merged into this pass's output, so the next pass
                // restores the same planes and downstream caches still match them.
                for (lane, channel) in channels.iter().enumerate() {
                    let single = ChannelSet::single(lane);
                    self.backend.set_cached_output(
                        CacheSlot::Channel(channel),
                        &images.select_channels(&single)?,
                        StageImages::new(output.images.select_channels(&single)?),
                    );
                }
            }
            StageInput::Whole(images) | StageInput::Selected { images, .. } => {
                self.backend
                    .set_cached_output(CacheSlot::Together, images, output);
            }
        }
        Ok(())
    }
}
