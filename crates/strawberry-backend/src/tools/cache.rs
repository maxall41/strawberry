use std::{
    collections::HashMap,
    ptr,
    sync::{Arc, Weak},
};

use image::RgbaImage;
use strawberry_types::{
    AutomaticSegmentationState, CacheSlot, ChannelSet, ClassId, CompositorState, ContrastState,
    CounterMode, CounterState, DecomposerState, DifferenceOfGaussiansState, GaussianBlurState,
    GrayscaleState, ImageCollection, LocalMaximaState, MorphologyState, NerveTracerState,
    ObjectSizeFilterState, RgbColor, RollingBallState, SegmentationOutputMode, Shape, SobelState,
    StageImages, ThresholdState, WatershedState,
};

pub trait SyncState {
    type Settings: PartialEq;

    /// Snapshot the settings that affect a tool's processing.
    fn capture_settings(&self) -> Self::Settings;

    /// Return whether settings affecting processing differ when the tool is active.
    fn processing_differs(&self, saved: &Self::Settings) -> bool {
        self.capture_settings() != *saved
    }
}

macro_rules! processing_states {
    ($($state:ty),* $(,)?) => {
        $(
            impl SyncState for $state {
                type Settings = Self;

                /// Capture the tool settings independently of pipeline enablement.
                fn capture_settings(&self) -> Self {
                    let mut settings = self.clone();
                    settings.is_enabled = false;
                    settings
                }
            }
        )*
    };
}
processing_states!(
    ContrastState,
    DecomposerState,
    DifferenceOfGaussiansState,
    GaussianBlurState,
    GrayscaleState,
    LocalMaximaState,
    MorphologyState,
    ObjectSizeFilterState,
    RollingBallState,
    SobelState,
    ThresholdState,
    WatershedState
);

impl SyncState for CompositorState {
    type Settings = Vec<bool>;

    /// Capture the channel selection used for composition, leaving out the runtime channel count.
    fn capture_settings(&self) -> Self::Settings {
        self.enabled_channels.clone()
    }
}

impl SyncState for CounterState {
    type Settings = CounterMode;

    /// Capture the mode that determines whether to detect objects.
    fn capture_settings(&self) -> Self::Settings {
        self.mode
    }
}

impl SyncState for NerveTracerState {
    type Settings = usize;

    /// Capture the channel used for tracing.
    fn capture_settings(&self) -> Self::Settings {
        self.selected_channel
    }
}

struct CachedRun<TSettings> {
    settings: TSettings,
    input_shape: Shape,
    // Weak references preserve plane identity without retaining the input pixels.
    input_planes: Vec<Weak<RgbaImage>>,
    output: StageImages,
}

/// Check that the collection still has the same shape and planes at each coordinate.
fn matches_input(
    input: &ImageCollection,
    shape: Shape,
    planes: impl Iterator<Item = *const RgbaImage>,
) -> bool {
    input.get_shape() == shape
        && planes
            .zip(input.planes())
            .all(|(previous, current)| ptr::eq(previous, Arc::as_ptr(current)))
}

/// The runs a tool has cached: one covering everything it processed together, or one per
/// channel, so a cache never holds both.
enum CachedRuns<TSettings> {
    Together(CachedRun<TSettings>),
    Channels(HashMap<usize, CachedRun<TSettings>>),
}

pub struct ToolCache<TState: SyncState> {
    runs: Option<CachedRuns<TState::Settings>>,
    cached_input: Option<ImageCollection>,
    reconciled: TState::Settings,
}

impl<TState: SyncState> ToolCache<TState> {
    /// Create an empty cache and record the initial settings.
    #[must_use]
    pub fn new(state: &TState) -> Self {
        Self {
            runs: None,
            cached_input: None,
            reconciled: state.capture_settings(),
        }
    }

    /// Keep the images a run received so canvas interaction can read them until the next run.
    pub fn remember_input(&mut self, images: &ImageCollection) {
        self.cached_input = Some(images.clone());
    }

    /// Return the images the last run received, if this tool remembers its input.
    #[must_use]
    pub const fn get_input(&self) -> Option<&ImageCollection> {
        self.cached_input.as_ref()
    }

    /// Return the run cached in `slot`, if any.
    fn get_run(&self, slot: CacheSlot) -> Option<&CachedRun<TState::Settings>> {
        match (slot, self.runs.as_ref()?) {
            (CacheSlot::Together, CachedRuns::Together(run)) => Some(run),
            (CacheSlot::Channel(channel), CachedRuns::Channels(runs)) => runs.get(&channel),
            _ => None,
        }
    }

    /// Check whether the input differs from the run cached in `slot`, or from the remembered
    /// canvas input when `Together` holds no run.
    #[must_use]
    pub fn input_differs(&self, slot: CacheSlot, input: &ImageCollection) -> bool {
        if let Some(cached) = self.get_run(slot) {
            return !matches_input(
                input,
                cached.input_shape,
                cached.input_planes.iter().map(Weak::as_ptr),
            );
        }
        // The remembered input is the whole collection a run received, so it can only stand in
        // for the entry covering that run.
        slot == CacheSlot::Together
            && self.cached_input.as_ref().is_some_and(|previous| {
                !matches_input(
                    input,
                    previous.get_shape(),
                    previous.planes().map(Arc::as_ptr),
                )
            })
    }

    /// Record current settings and report whether the processing settings changed.
    pub fn reconcile(&mut self, state: &TState) -> bool {
        if !state.processing_differs(&self.reconciled) {
            return false;
        }
        self.reconciled = state.capture_settings();
        true
    }

    /// Return the images cached in `slot` when the settings, shape, and ordered input planes
    /// still match.
    #[must_use]
    pub fn valid_output(
        &self,
        state: &TState,
        slot: CacheSlot,
        input: &ImageCollection,
    ) -> Option<StageImages> {
        let cached = self.get_run(slot)?;
        if state.processing_differs(&cached.settings) || self.input_differs(slot, input) {
            return None;
        }
        Some(cached.output.clone())
    }

    /// Keep the output of a successful run in `slot` with the input and settings that produced
    /// it, replacing any runs cached in the other kind of slot.
    pub fn store_output(
        &mut self,
        state: &TState,
        slot: CacheSlot,
        input: &ImageCollection,
        output: StageImages,
    ) {
        let run = CachedRun {
            settings: state.capture_settings(),
            input_shape: input.get_shape(),
            input_planes: input.planes().map(Arc::downgrade).collect(),
            output,
        };
        match (slot, &mut self.runs) {
            (CacheSlot::Channel(channel), Some(CachedRuns::Channels(runs))) => {
                runs.insert(channel, run);
            }
            (CacheSlot::Channel(channel), runs) => {
                *runs = Some(CachedRuns::Channels(HashMap::from([(channel, run)])));
            }
            (CacheSlot::Together, runs) => *runs = Some(CachedRuns::Together(run)),
        }
    }

    /// Discard the run cached in one slot.
    pub fn discard(&mut self, slot: CacheSlot) {
        match (slot, &mut self.runs) {
            (CacheSlot::Channel(channel), Some(CachedRuns::Channels(runs))) => {
                runs.remove(&channel);
            }
            (CacheSlot::Together, runs @ Some(CachedRuns::Together(_))) => *runs = None,
            _ => {}
        }
    }

    /// Keep only the runs cached for these channels, leaving a `Together` run untouched.
    pub fn retain_channels(&mut self, channels: &ChannelSet) {
        if let Some(CachedRuns::Channels(runs)) = &mut self.runs {
            runs.retain(|&channel, _| channels.contains(channel));
        }
    }

    /// Clear every slot's reusable output while keeping input for canvas interaction.
    pub fn invalidate(&mut self) {
        self.runs = None;
    }

    /// Clear cached output, its settings, and the remembered input.
    pub fn invalidate_all(&mut self) {
        self.invalidate();
        self.cached_input = None;
    }
}

#[derive(PartialEq, Eq)]
pub struct SegmentationSettings {
    training: bool,
    show_overlay: bool,
    threshold: Option<u32>,
    selected_channel: usize,
    class_colors: Vec<(ClassId, RgbColor)>,
    output_mode: SegmentationOutputMode,
    output_class: ClassId,
    model_revision: u64,
}

/// Return the exact threshold used in inference, when thresholding is enabled.
fn get_segmentation_threshold(state: &AutomaticSegmentationState) -> Option<u32> {
    (!state.training && state.use_threshold).then_some(state.threshold_value.to_bits())
}

/// Iterate over the class colors in class ID order.
fn get_class_colors(
    state: &AutomaticSegmentationState,
) -> impl Iterator<Item = (ClassId, RgbColor)> + '_ {
    state.classes.iter().map(|(&id, class)| (id, class.color))
}

impl SyncState for AutomaticSegmentationState {
    type Settings = SegmentationSettings;

    /// Capture the parameters used for the training preview or segmentation output.
    fn capture_settings(&self) -> Self::Settings {
        SegmentationSettings {
            training: self.training,
            show_overlay: self.training && self.show_overlay,
            threshold: get_segmentation_threshold(self),
            selected_channel: self.selected_channel,
            class_colors: get_class_colors(self).collect(),
            output_mode: self.output_mode,
            output_class: self.output_class,
            model_revision: self.model_revision,
        }
    }

    /// Compare processing parameters directly, borrowing class colors from the live state.
    fn processing_differs(&self, saved: &Self::Settings) -> bool {
        self.training != saved.training
            || (self.training && self.show_overlay != saved.show_overlay)
            || get_segmentation_threshold(self) != saved.threshold
            || self.selected_channel != saved.selected_channel
            || self.output_mode != saved.output_mode
            || self.output_class != saved.output_class
            || self.model_revision != saved.model_revision
            || get_class_colors(self).ne(saved.class_colors.iter().copied())
    }
}
