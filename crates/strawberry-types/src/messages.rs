use image::RgbaImage;
use std::path::PathBuf;
use std::sync::Arc;
use strawberry_processing::local_maxima::ThresholdType;
use strawberry_processing::segmentation::{FeatureConfig, ForestConfig, InferenceConfig};
use strawberry_processing::threshold::AutoThresholdMethod;

use super::{
    AnnotationGrid, AnnotationKind, AnnotationLayerId, AnnotationPlacement, AnnotationSelection,
    BackendToolType, BrushRadius, CanvasTarget, ClassId, Coordinates, CountReviewTarget,
    DatasetImportMode, ExportScope, ImageArrangement, ObjectSizeFilterMode, Position, RgbColor,
    SegmentationOutputMode, Shape, StrokeId, ToolState, overlay::OverlayCollection,
};

/// The displayed output plane.
#[derive(Debug, Clone)]
pub struct OutputFrame {
    pub load_generation: u64,
    pub coordinates: Coordinates,
    pub shape: Shape,
    pub image: Arc<RgbaImage>,
    pub grid: AnnotationGrid,
    pub revision: u64,
    pub annotation_overlays: OverlayCollection,
    pub annotation_layers_for_export: Vec<AnnotationLayerId>,
    /// False when a failed run left an older result on screen.
    pub is_current: bool,
}

#[derive(Debug, Clone)]
pub enum CompositorMessage {
    ToggleVisibility(bool, u16),
}

#[derive(Debug, Clone)]
pub enum DecomposerMessage {
    ToggleVisibility(bool, u16),
}

#[derive(Debug, Clone)]
pub enum ContrastMessage {
    SetMinMax(f32, f32),
}

#[derive(Debug, Clone)]
pub enum GaussianBlurMessage {
    SetSigma(f32),
}

#[derive(Debug, Clone)]
pub enum DifferenceOfGaussiansMessage {
    SetSmallSigma(f32),
    SetLargeSigma(f32),
}

#[derive(Debug, Clone)]
pub enum LocalMaximaMessage {
    SetParameters(u32, ThresholdType, bool), // min_distance, threshold, exclude_border
}

#[derive(Debug, Clone)]
pub enum MorphologyMessage {
    SetOperation(strawberry_processing::morphology::MorphologyOperation),
    SetElementSize(u32),
}

#[derive(Debug, Clone)]
pub enum ObjectSizeFilterMessage {
    SetMode(ObjectSizeFilterMode),
    SetSize(u32),
}

#[derive(Debug, Clone)]
pub enum RollingBallMessage {
    SetBallRadius(u32),
}

#[derive(Debug, Clone)]
pub enum ThresholdMessage {
    SetThresholdValue(u8),
    SetAutoThreshold(bool),
    SetAutoMethod(AutoThresholdMethod),
}

#[derive(Debug, Clone)]
pub enum WatershedMessage {
    SetParameters(f32, u32), // sigma, min_distance
}

#[derive(Debug, Clone)]
pub enum AutomaticSegmentationMessage {
    SetTraining(bool),
    SetShowOverlay(bool),
    SetOverlayOpacity(u8),
    ToggleThreshold(bool),
    SetThreshold(f32),
    AddClass,
    RenameClass(ClassId, String),
    SetClassColor(ClassId, RgbColor),
    DeleteClass(ClassId),
    ToggleClassVisibility(ClassId),
    SetPreviewSelected(bool),
    SetOutputMode(SegmentationOutputMode),
    SetOutputClass(ClassId),
    SetBrush(AnnotationKind),
    SetBrushRadius(BrushRadius),
    SelectChannel(usize),
    SetFeatures(FeatureConfig),
    SetForest(ForestConfig),
    SetInference(InferenceConfig),
    SelectStroke(StrokeId),
    ToggleStrokeVisibility(StrokeId),
    DeleteStroke(StrokeId),
    UndoStroke,
    ClearAnnotations,
    TrainModel,
    SaveModel(PathBuf),
    LoadModel(PathBuf),
    SaveDataset(PathBuf),
    LoadDataset(PathBuf, DatasetImportMode),
}

#[derive(Debug, Clone)]
pub enum SobelMessage {
    SetThreshold(f32),
    ToggleThreshold(bool),
}

#[derive(Debug, Clone)]
pub enum NerveTracerMessage {
    CommitCurrentPathSegments(AnnotationSelection),
    DeleteUncomittedPathSegment(usize, AnnotationSelection),
    DeletePathSegmentInCommitedPath(usize, usize, AnnotationSelection),
    DeletePath(usize, AnnotationSelection),
    LoadTraces(PathBuf, AnnotationPlacement, AnnotationSelection),
    SelectChannel(usize),
}

// Note: counter module types need to be forward-declared since they're in the backend crate
// We use a placeholder type here that will be resolved when the backend crate depends on this
#[derive(Debug, Clone)]
pub enum CountMessage {
    NewCountType(u16),
    DeleteCountType(u16),
    ToggleCountTypeVisibility(u16),
    SetMode(CounterMode),
    SetActiveCountType(u16),
    SetActiveTool(Option<CounterTool>),
    LoadCounts(PathBuf, AnnotationPlacement, AnnotationSelection),
    CopyToManual,
    ReviewNavigatePrevious,
    ReviewNavigateNext,
    DeleteCurrentCount(CountReviewTarget),
    DeletionLasso(Vec<(u64, u64)>),
}

// Import counter types from state module
use crate::{CounterMode, CounterTool};

#[derive(Debug, Clone)]
pub enum PipelineObjectMessage {
    AutomaticSegmentationMessage(AutomaticSegmentationMessage),
    DecomposerMessage(DecomposerMessage),
    CompositorMessage(CompositorMessage),
    ContrastMessage(ContrastMessage),
    DifferenceOfGaussiansMessage(DifferenceOfGaussiansMessage),
    GaussianBlurMessage(GaussianBlurMessage),
    LocalMaximaMessage(LocalMaximaMessage),
    MorphologyMessage(MorphologyMessage),
    ObjectSizeFilterMessage(ObjectSizeFilterMessage),
    RollingBallMessage(RollingBallMessage),
    SobelMessage(SobelMessage),
    ThresholdMessage(ThresholdMessage),
    WatershedMessage(WatershedMessage),
    CountMessage(CountMessage),
    NerveTracerMessage(NerveTracerMessage),
}

/// Severity of a `UserFeedback` toast; drives the toast's progress bar color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedbackLevel {
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone)]
pub struct PipelineProgress {
    /// 0-based position of the active stage among the stages visited in this pass.
    pub stage: usize,
    /// Number of stages visited in this pass, including restored outputs.
    pub total: usize,
    /// Display name
    pub name: String,
    /// Plane counts when the stage reports progress within its own work.
    pub planes: Option<PlaneProgress>,
}

#[derive(Debug, Clone, Copy)]
pub struct PlaneProgress {
    /// Number of planes the stage has finished processing.
    pub completed: usize,
    /// Number of planes the stage processes in this run.
    pub total: usize,
}

#[derive(Debug, Clone)]
pub enum FrontendMessage {
    ToolEvent { id: super::ToolId, event: Box<Self> },
    UserFeedback(String, FeedbackLevel),
    ReturnOverlays(crate::overlay::OverlayCollection),
    SnapToPosition(f32, f32),
    PipelineProgress(PipelineProgress),
    PipelineFinished,
    LostChannelsWarning(String),
}

impl FrontendMessage {
    /// Create an error feedback message.
    pub fn error(message: impl Into<String>) -> Self {
        Self::UserFeedback(message.into(), FeedbackLevel::Error)
    }

    /// Create a success feedback message.
    pub fn success(message: impl Into<String>) -> Self {
        Self::UserFeedback(message.into(), FeedbackLevel::Success)
    }
}

pub type CommandSender = tokio::sync::mpsc::UnboundedSender<PipelineCommand>;
pub type CommandResult = tokio::sync::oneshot::Sender<Result<(), String>>;

/// All frontend and CLI mutations share this ordered queue.
#[derive(Debug)]
pub enum PipelineCommand {
    AddTool {
        kind: BackendToolType,
        reply: tokio::sync::oneshot::Sender<Result<super::ToolId, String>>,
    },
    RemoveTool(super::ToolId),
    SetEnabled {
        id: super::ToolId,
        enabled: bool,
    },
    SelectTool(Option<super::ToolId>),
    ToggleToolChannel {
        id: super::ToolId,
        channel: usize,
    },
    DismissLostChannels(super::ToolId),
    MoveTool {
        id: super::ToolId,
        before: Option<super::ToolId>,
    },
    ToolMessage {
        id: super::ToolId,
        message: PipelineObjectMessage,
    },
    SubscribePipeline(
        tokio::sync::oneshot::Sender<tokio::sync::watch::Receiver<super::PipelineState>>,
    ),
    SubscribeTool {
        id: super::ToolId,
        reply: tokio::sync::oneshot::Sender<Option<tokio::sync::watch::Receiver<ToolState>>>,
    },
    LoadPipeline {
        path: PathBuf,
        cli: bool,
        reply: CommandResult,
    },
    SavePipeline {
        path: PathBuf,
        reply: CommandResult,
    },
    Load {
        files: Vec<PathBuf>,
        arrangement: ImageArrangement,
        reply: CommandResult,
    },
    SelectView {
        coordinates: Coordinates,
        load_generation: u64,
    },
    SaveOutput {
        path: PathBuf,
        scope: ExportScope,
        reply: CommandResult,
    },
    SaveAnnotations {
        layer: AnnotationLayerId,
        tile: Position,
        load_generation: u64,
        path: PathBuf,
        reply: CommandResult,
    },
    HandleClick(u64, u64, CanvasTarget),
    RequestOverlays,
    InteractionStart(u64, u64, CanvasTarget),
    InteractionMove(u64, u64, CanvasTarget),
    InteractionEnd(CanvasTarget),
}
