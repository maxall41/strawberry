use image::RgbaImage;
use std::path::PathBuf;
use std::sync::Arc;
use strawberry_processing::local_maxima::ThresholdType;
use strawberry_processing::segmentation::{FeatureConfig, ForestConfig, InferenceConfig};
use strawberry_processing::threshold::AutoThresholdMethod;
use strawberry_processing::z_stack::ZStackMethod;

use super::{
    AnnotationKind, AnnotationLayerKey, AnnotationLayerKind, AnnotationLayerTarget,
    AnnotationLoadConfirmation, AnnotationSnapshot, BackendToolType, BrushRadius, CanvasTarget,
    ClassId, Coordinates, DatasetImportMode, ExportScope, GeneratedLayerTarget, ImageArrangement,
    InputGeometry, ManualAnnotationTool, ManualLayerTarget, ObjectSizeFilterMode, RgbColor,
    SegmentationOutputMode, StrokeId, ToolState,
};

/// The displayed output plane.
#[derive(Debug, Clone)]
pub struct OutputFrame {
    pub load_generation: u64,
    pub coordinates: Coordinates,
    pub geometry: InputGeometry,
    pub image: Arc<RgbaImage>,
    pub process_revision: u64,
    pub annotation_input_revision: u64,
    pub annotations: Arc<AnnotationSnapshot>,
    pub segmentation_labeling: bool,
    pub is_current: bool,
}

impl OutputFrame {
    /// Build the canvas target corresponding to this displayed frame.
    #[must_use]
    pub const fn get_canvas_target(&self) -> CanvasTarget {
        CanvasTarget {
            load_generation: self.load_generation,
            grid: self.geometry.grid,
            coordinates: self.coordinates,
            process_revision: self.process_revision,
            annotation_input_revision: self.annotation_input_revision,
        }
    }
}

#[derive(Debug, Clone)]
pub enum CompositorMessage {
    ToggleVisibility(usize),
}

#[derive(Debug, Clone)]
pub enum DecomposerMessage {
    ToggleVisibility(usize),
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
pub enum ZStackMessage {
    SetMethod(ZStackMethod),
}

/// How to resolve completed draft segments before saving a trace layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftResolution {
    RequireResolved,
    Commit,
    Discard,
}

/// Actions on the selected layer or its records on the displayed plane.
#[derive(Clone, Debug)]
pub enum AnnotationEdit {
    AddCountType,
    DeleteCountType(usize),
    ToggleCountTypeVisibility(usize),
    SelectCountType(usize),
    ReviewCount { type_id: usize, index: usize },
    NavigateCounts { forward: bool },
    DeleteCount { type_id: usize, index: usize },
    CommitPath,
    DeleteDraft(usize),
    DeletePath(usize),
    DeleteSegment { path: usize, segment: usize },
}

/// Layer and file operations owned by the annotation editor.
#[derive(Clone, Debug)]
pub enum AnnotationCommand {
    SetMode(Option<ManualAnnotationTool>),
    CreateLayer(AnnotationLayerKind),
    SelectLayer(AnnotationLayerKey),
    RenameLayer {
        target: ManualLayerTarget,
        name: String,
    },
    DeleteLayer {
        target: ManualLayerTarget,
    },
    ToggleVisibility(AnnotationLayerKey),
    ConvertToManual(GeneratedLayerTarget),
    Edit {
        target: AnnotationLayerTarget,
        edit: AnnotationEdit,
    },
    Save {
        target: AnnotationLayerTarget,
        path: PathBuf,
        drafts: DraftResolution,
    },
    Load {
        path: PathBuf,
    },
}

impl AnnotationCommand {
    /// Return the confirmation message shown after a file operation succeeds.
    #[must_use]
    pub const fn get_success_message(&self) -> Option<&'static str> {
        match self {
            Self::Save { .. } => Some("Annotations saved"),
            Self::Load { .. } => Some("Annotations loaded"),
            _ => None,
        }
    }
}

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
    ZStackMessage(ZStackMessage),
    ThresholdMessage(ThresholdMessage),
    WatershedMessage(WatershedMessage),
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

/// Describes state a single tool will discard when its upstream input changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResetNotice {
    pub label: String,
    pub impact: String,
}

/// Requests user confirmation before an edit resets input-dependent downstream tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputChangeConfirmation {
    pub id: u64,
    pub affected: Vec<ToolResetNotice>,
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
    ResolveInputChange {
        id: u64,
        confirmed: bool,
    },
    SubscribeInputChange(
        tokio::sync::oneshot::Sender<tokio::sync::watch::Receiver<Option<InputChangeConfirmation>>>,
    ),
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
        confirmed_annotations: Option<AnnotationLoadConfirmation>,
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
    Annotations {
        target: CanvasTarget,
        command: AnnotationCommand,
        reply: CommandResult,
    },
    HandleClick(u64, u64, CanvasTarget),
    RequestOverlays,
    InteractionStart(u64, u64, CanvasTarget),
    InteractionMove(u64, u64, CanvasTarget),
    InteractionEnd(CanvasTarget),
}
