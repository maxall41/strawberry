use core::fmt;
use std::collections::HashMap;

use crate::{ChannelCaching, ChannelHandling, Position, ToolChannels};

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
    NerveTracer,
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
            Self::NerveTracer => "Nerve Tracer",
        }
    }

    /// Return whether this kind takes a channel selection and, if it does, how it caches.
    ///
    /// The Compositor, Decomposer, Nerve Tracer and Automatic Segmentation index channels
    /// themselves, so they receive the whole input. The Counter merges detections across its
    /// channels, so it caches them together. The other tools process each plane on its own, so
    /// they cache each channel separately.
    #[must_use]
    pub const fn get_channel_handling(&self) -> ChannelHandling {
        match self {
            Self::AutomaticSegmentation
            | Self::Compositor
            | Self::Decomposer
            | Self::NerveTracer => ChannelHandling::WholeInput,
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
    pub annotation_exports: crate::AnnotationExports,
    pub tools: Vec<ToolSummary>,
    pub selected_tool: Option<ToolId>,
}

/// Where annotations read from a file are placed among the loaded positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationPlacement {
    /// Place every annotation on the current position.
    CurrentPosition,
    /// Place each annotation on the position its slice number refers to on the current tile.
    SplitByPosition,
}

impl AnnotationPlacement {
    /// Return the position an annotation saved on `saved` loads onto while `selected` is shown.
    #[must_use]
    pub const fn get_target(self, selected: Position, saved: Position) -> Position {
        match self {
            Self::CurrentPosition => selected,
            Self::SplitByPosition => saved,
        }
    }

    /// Create the map that gathers imported annotations by target position. Loading onto the
    /// current position starts it with that position empty, so the import replaces the
    /// position's annotations even when the file holds none.
    #[must_use]
    pub fn create_import_map<T: Default>(self, selected: Position) -> HashMap<Position, T> {
        match self {
            Self::CurrentPosition => HashMap::from([(selected, T::default())]),
            Self::SplitByPosition => HashMap::new(),
        }
    }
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
    Message(crate::PipelineObjectMessage),
    HandleClick(u64, u64),
    InteractionStart(u64, u64),
    InteractionMove(u64, u64),
    InteractionEnd,
}
