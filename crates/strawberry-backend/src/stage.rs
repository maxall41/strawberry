use std::iter;

use anyhow::Result;
use strawberry_types::{
    CacheSlot, ChannelCaching, ChannelHandling, ChannelSet, ImageCollection, ReportPlaneProgress,
    ToolChannels,
};

use crate::tools::manager::{ChannelLossPolicy, ToolInstance};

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
    Hit(ImageCollection),
    /// Some or all of the output is missing. The tool processes `work`, and its result merges
    /// into `merge_target`: the full collection with any cached channels already merged in.
    Miss {
        merge_target: ImageCollection,
        work: StageInput,
    },
}

/// Return the set holding one channel, or one lane of a sub-collection.
fn get_single_channel(channel: usize) -> ChannelSet {
    iter::once(channel).collect()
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
        let is_enabled = self.backend.is_enabled();
        let input = match (
            self.backend.iam().get_channel_handling(),
            &mut self.channels,
        ) {
            (ChannelHandling::Selected(caching), Some(channels)) => {
                channels.record_input_channel_count(images.get_shape().c);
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
                if processed.is_empty() {
                    self.backend.clear_processed_results();
                }
                StageInput::Selected {
                    images: images.select_channels(&processed)?,
                    channels: processed,
                    caching,
                }
            }
            _ => StageInput::Whole(images.clone()),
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
                    let channel_input = images.select_channels(&get_single_channel(channel))?;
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
                Some(output) => CacheLookup::Hit(input.merge_output(merge_target, &output)?),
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
            let single = get_single_channel(channel);
            let channel_input = images.select_channels(&single)?;
            match self
                .backend
                .valid_cached_output(CacheSlot::Channel(channel), &channel_input)
            {
                Some(output) => merge_target.replace_channels(&single, &output)?,
                None => missing.extend([channel]),
            }
        }
        if missing.is_empty() {
            return Ok(CacheLookup::Hit(merge_target));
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
    /// Returns an error if processing fails or changes the number of selected channels.
    pub async fn process_missed_stage(
        &mut self,
        work: StageInput,
        merge_target: ImageCollection,
        report: ReportPlaneProgress,
    ) -> Result<ImageCollection> {
        self.discard_replaced_cache_entries(&work);
        let mut output = work.get_images().clone();
        let result = self.backend.process(&mut output, report).await;
        self.backend.acknowledge_processed_state();
        result?;
        // Merging first checks the output's shape before any of it is cached.
        let merged = work.merge_output(merge_target, &output)?;
        self.store_stage_output(&work, output)?;
        Ok(merged)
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
                    .as_ref()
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
    fn store_stage_output(&mut self, work: &StageInput, output: ImageCollection) -> Result<()> {
        match work {
            StageInput::Selected {
                channels,
                images,
                caching: ChannelCaching::Separately,
            } => {
                // Each entry keeps the planes merged into this pass's output, so the next pass
                // restores the same planes and downstream caches still match them.
                for (lane, channel) in channels.iter().enumerate() {
                    let single = get_single_channel(lane);
                    self.backend.set_cached_output(
                        CacheSlot::Channel(channel),
                        &images.select_channels(&single)?,
                        output.select_channels(&single)?,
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
