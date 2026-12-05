use core::fmt;
use std::{collections::HashMap, sync::Arc};

use super::{
    AnnotationGrid, AnnotationRecords, ChannelCaching, ChannelHandling, ImageCollection,
    PipelineObjectMessage, Position, Shape, ToolChannels,
};

/// Coalesces processing requests at the earliest requested tool index.
#[derive(Default)]
pub struct PendingProcessing {
    from: Option<usize>,
}

impl PendingProcessing {
    /// Schedule processing without skipping any earlier pending work.
    pub fn request_processing(&mut self, from: usize) {
        self.from = Some(self.from.map_or(from, |index| index.min(from)));
    }

    /// Consume the pending request at a processing boundary.
    pub const fn take(&mut self) -> Option<usize> {
        self.from.take()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BackendToolType {
    AutomaticSegmentation,
    Compositor,
    Counter,
    Contrast,
    DifferenceOfGaussians,
    GaussianBlur,
    Grayscale,
    LocalMaxima,
    Morphology,
    ObjectSizeFilter,
    RollingBall,
    Sobel,
    Threshold,
    Watershed,
    Decomposer,
    ZStack,
}

impl BackendToolType {
    /// Return the name the interface shows for this kind, such as "Gaussian Blur".
    #[must_use]
    pub const fn get_label(&self) -> &'static str {
        match self {
            Self::AutomaticSegmentation => "Automatic Segmentation",
            Self::Compositor => "Compositor",
            Self::Counter => "Counter",
            Self::Contrast => "Contrast",
            Self::DifferenceOfGaussians => "Difference of Gaussians",
            Self::GaussianBlur => "Gaussian Blur",
            Self::Grayscale => "Grayscale",
            Self::LocalMaxima => "Local Maxima",
            Self::Morphology => "Morphology",
            Self::ObjectSizeFilter => "Object Size Filter",
            Self::RollingBall => "Rolling Ball",
            Self::Sobel => "Sobel",
            Self::Threshold => "Threshold",
            Self::Watershed => "Watershed",
            Self::Decomposer => "Decomposer",
            Self::ZStack => "Z Stack",
        }
    }

    /// Return whether this kind takes a channel selection and, if it does, how it caches.
    ///
    /// Tools that manage their own channels or change the grid receive the whole input.
    /// The Counter combines detections across its selected channels. Other filters cache each
    /// channel separately.
    #[must_use]
    pub const fn get_channel_handling(&self) -> ChannelHandling {
        match self {
            Self::AutomaticSegmentation
            | Self::Compositor
            | Self::Decomposer
            | Self::ZStack => ChannelHandling::WholeInput,
            Self::Counter => ChannelHandling::Selected(ChannelCaching::Together),
            Self::Contrast
            | Self::DifferenceOfGaussians
            | Self::GaussianBlur
            | Self::Grayscale
            | Self::LocalMaxima
            | Self::Morphology
            | Self::ObjectSizeFilter
            | Self::RollingBall
            | Self::Sobel
            | Self::Threshold
            | Self::Watershed => ChannelHandling::Selected(ChannelCaching::Separately),
        }
    }

    /// Return the serialized pipeline-archive state tag for this tool kind.
    #[must_use]
    pub const fn get_state_tag(&self) -> &'static str {
        match self {
            Self::AutomaticSegmentation => "AutomaticSegmentationState",
            Self::Compositor => "CompositorState",
            Self::Counter => "CounterState",
            Self::Contrast => "ContrastState",
            Self::DifferenceOfGaussians => "DifferenceOfGaussiansState",
            Self::GaussianBlur => "GaussianBlurState",
            Self::Grayscale => "GrayscaleState",
            Self::LocalMaxima => "LocalMaximaState",
            Self::Morphology => "MorphologyState",
            Self::ObjectSizeFilter => "ObjectSizeFilterState",
            Self::RollingBall => "RollingBallState",
            Self::Sobel => "SobelState",
            Self::Threshold => "ThresholdState",
            Self::Watershed => "WatershedState",
            Self::Decomposer => "DecomposerState",
            Self::ZStack => "ZStackState",
        }
    }

    /// Resolve a serialized pipeline-archive state tag into its tool kind.
    #[must_use]
    pub fn from_state_tag(tag: &str) -> Option<Self> {
        match tag {
            "AutomaticSegmentationState" => Some(Self::AutomaticSegmentation),
            "CompositorState" => Some(Self::Compositor),
            "ContrastState" => Some(Self::Contrast),
            "CounterState" | "AutomaticCounterState" => Some(Self::Counter),
            "DecomposerState" => Some(Self::Decomposer),
            "DifferenceOfGaussiansState" => Some(Self::DifferenceOfGaussians),
            "GaussianBlurState" => Some(Self::GaussianBlur),
            "GrayscaleState" => Some(Self::Grayscale),
            "LocalMaximaState" => Some(Self::LocalMaxima),
            "MorphologyState" => Some(Self::Morphology),
            "ObjectSizeFilterState" => Some(Self::ObjectSizeFilter),
            "RollingBallState" => Some(Self::RollingBall),
            "SobelState" => Some(Self::Sobel),
            "ThresholdState" => Some(Self::Threshold),
            "WatershedState" => Some(Self::Watershed),
            "ZStackState" => Some(Self::ZStack),
            _ => None,
        }
    }
}

impl fmt::Display for BackendToolType {
    /// Format the tool kind using its variant name.
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// Return the names the interface shows for a stack of tools in order: each kind's label,
/// numbered when the kind appears more than once, such as "Gaussian Blur 2".
#[must_use]
pub fn get_tool_instance_labels(kinds: &[BackendToolType]) -> Vec<String> {
    let mut totals: HashMap<&BackendToolType, usize> = HashMap::new();
    for kind in kinds {
        let total = totals.entry(kind).or_default();
        *total = total.saturating_add(1);
    }
    let mut ordinals: HashMap<&BackendToolType, usize> = HashMap::new();
    kinds
        .iter()
        .map(|kind| {
            let ordinal = ordinals.entry(kind).or_default();
            *ordinal = ordinal.saturating_add(1);
            if totals.get(kind).is_some_and(|&total| total > 1) {
                format!("{} {ordinal}", kind.get_label())
            } else {
                kind.get_label().to_owned()
            }
        })
        .collect()
}

/// Stable identity within a pipeline session. Runtime IDs are never persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ToolId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSummary {
    pub id: ToolId,
    pub kind: BackendToolType,
    pub is_enabled: bool,
    /// The tool's channel selection, or `None` for kinds that receive the whole input.
    pub channels: Option<ToolChannels>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipelineState {
    pub tools: Vec<ToolSummary>,
    pub selected_tool: Option<ToolId>,
}

/// Controls which planes should be exported
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportScope {
    /// Write the displayed image.
    CurrentView,
    /// Write the channels at the displayed position composited into one image.
    CompositeView,
    /// Write every image the viewer can show as TIFF ZIP archive.
    AllViews,
}

#[derive(Debug, Clone)]
pub enum ToolInput {
    Message(PipelineObjectMessage),
    HandleClick(u64, u64),
    InteractionStart(u64, u64),
    InteractionMove(u64, u64),
    InteractionEnd,
}

/// Output produced and cached by a single pipeline stage run.
#[derive(Clone)]
pub struct StageOutput {
    pub images: ImageCollection,
    pub derived: Option<Arc<AnnotationRecords>>,
}

impl StageOutput {
    /// Wrap processed images with no derived annotation records.
    #[must_use]
    pub const fn new(images: ImageCollection) -> Self {
        Self {
            images,
            derived: None,
        }
    }

    /// Wrap processed images together with image-derived annotation records.
    #[must_use]
    pub fn with_annotations(images: ImageCollection, records: AnnotationRecords) -> Self {
        Self {
            images,
            derived: Some(Arc::new(records)),
        }
    }
}

/// Grid coordinate space and stack shape shared by a stage input or output frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputGeometry {
    pub grid: AnnotationGrid,
    pub shape: Shape,
}

impl InputGeometry {
    /// Return whether this geometry's stack contains the given position.
    #[must_use]
    pub const fn contains_position(self, position: Position) -> bool {
        self.shape.contains_position(position)
    }
}
