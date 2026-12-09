use std::rc::Rc;

use gpui::{Action, App, AppContext, Entity, Focusable, Render, SharedString};
use strawberry_types::{BackendToolType, CommandSender, ToolFrontend, ToolId};

use crate::gui::sidebar::{PanelFactory, ToolPanel, ToolRegistration, ToolSidebar};
use crate::shortcuts::{AppShortcut, PipelineShortcut, get_palette_shortcuts};
use crate::tools::FrontendMessageHandler;
use crate::tools::automatic_segmentation::AutomaticSegmentationView;
use crate::tools::compositor::CompositorView;
use crate::tools::contrast::ContrastView;
use crate::tools::decomposer::DecomposerView;
use crate::tools::difference_of_gaussians::DifferenceOfGaussiansView;
use crate::tools::gaussian_blur::GaussianBlurView;
use crate::tools::local_maxima::LocalMaximaView;
use crate::tools::morphology::MorphologyView;
use crate::tools::object_size_filter::ObjectSizeFilterView;
use crate::tools::rolling_ball::RollingBallView;
use crate::tools::sobel::SobelView;
use crate::tools::threshold::ThresholdView;
use crate::tools::watershed::WatershedView;
use crate::tools::z_stack::ZStackView;

/// The right-aligned text on a palette row: e.g., "Add tool" or a formatted keyboard shortcut.
pub enum CommandHint {
    /// A pre-formatted key sequence, e.g. `"⌘K P S"`.
    Shortcut(SharedString),
    /// A grouping label, e.g. `"Add tool"`.
    Category(&'static str),
}

impl CommandHint {
    /// Return the text shown at the end of the palette row.
    pub fn label(&self) -> SharedString {
        match self {
            Self::Shortcut(keys) => keys.clone(),
            Self::Category(text) => SharedString::new_static(text),
        }
    }
}

pub struct PalleteCommand {
    pub label: &'static str,
    pub hint: CommandHint,
    pub action: Box<dyn Action>,
}

/// Registers a tool kind with the sidebar and returns its palette command; `factory` builds
/// the tool's controls, or is `None` for a tool without any.
fn register_tool_kind(
    cx: &mut App,
    sidebar: &Entity<ToolSidebar>,
    kind: BackendToolType,
    factory: Option<PanelFactory>,
) -> PalleteCommand {
    let label = kind.get_label();
    sidebar.update(cx, |sidebar, _| {
        sidebar.register(ToolRegistration::new(kind.clone(), factory));
    });

    PalleteCommand {
        label,
        hint: CommandHint::Category("Add tool"),
        action: Box::new(AppShortcut::new(PipelineShortcut::AddTool(kind))),
    }
}

/// Registers a tool kind whose lazily initialized view holds its controls.
fn register_tool<T>(
    cx: &mut App,
    sidebar: &Entity<ToolSidebar>,
    kind: BackendToolType,
    view_sender: CommandSender,
    constructor: impl Fn(ToolId, CommandSender, &App) -> T + 'static,
) -> PalleteCommand
where
    T: ToolFrontend + FrontendMessageHandler + Render + Focusable + 'static,
{
    let factory: PanelFactory = Rc::new(move |id, window, cx| {
        let mut tool = constructor(id, view_sender.clone(), cx);
        let tool = cx.new(|cx| {
            cx.on_focus_in(&tool.base().focus_handle, window, |tool: &mut T, _, _| {
                tool.base().select();
            })
            .detach();
            tool.initialize(window, cx);
            tool
        });
        ToolPanel {
            focus: tool.read(cx).focus_handle(cx),
            view: tool.into(),
        }
    });
    register_tool_kind(cx, sidebar, kind, Some(factory))
}

/// Register every tool kind on the sidebar and return the palette's command list.
#[expect(
    clippy::too_many_lines,
    reason = "Keep the declarative tool registration table together"
)]
pub fn install(
    cx: &mut App,
    sidebar: &Entity<ToolSidebar>,
    tx: CommandSender,
) -> Rc<[PalleteCommand]> {
    let mut commands = vec![
        register_tool(
            cx,
            sidebar,
            BackendToolType::Compositor,
            tx.clone(),
            CompositorView::new,
        ),
        register_tool(
            cx,
            sidebar,
            BackendToolType::Contrast,
            tx.clone(),
            ContrastView::new,
        ),
        register_tool_kind(cx, sidebar, BackendToolType::Counter, None),
        register_tool(
            cx,
            sidebar,
            BackendToolType::GaussianBlur,
            tx.clone(),
            GaussianBlurView::new,
        ),
        register_tool(
            cx,
            sidebar,
            BackendToolType::DifferenceOfGaussians,
            tx.clone(),
            DifferenceOfGaussiansView::new,
        ),
        register_tool_kind(cx, sidebar, BackendToolType::Grayscale, None),
        register_tool(
            cx,
            sidebar,
            BackendToolType::Threshold,
            tx.clone(),
            ThresholdView::new,
        ),
        register_tool(
            cx,
            sidebar,
            BackendToolType::LocalMaxima,
            tx.clone(),
            LocalMaximaView::new,
        ),
        register_tool(
            cx,
            sidebar,
            BackendToolType::Morphology,
            tx.clone(),
            MorphologyView::new,
        ),
        register_tool(
            cx,
            sidebar,
            BackendToolType::RollingBall,
            tx.clone(),
            RollingBallView::new,
        ),
        register_tool(
            cx,
            sidebar,
            BackendToolType::ObjectSizeFilter,
            tx.clone(),
            ObjectSizeFilterView::new,
        ),
        register_tool(
            cx,
            sidebar,
            BackendToolType::AutomaticSegmentation,
            tx.clone(),
            AutomaticSegmentationView::new,
        ),
        register_tool(
            cx,
            sidebar,
            BackendToolType::Watershed,
            tx.clone(),
            WatershedView::new,
        ),
        register_tool(
            cx,
            sidebar,
            BackendToolType::Decomposer,
            tx.clone(),
            DecomposerView::new,
        ),
        register_tool(
            cx,
            sidebar,
            BackendToolType::Sobel,
            tx.clone(),
            SobelView::new,
        ),
        register_tool(cx, sidebar, BackendToolType::ZStack, tx, ZStackView::new),
    ];

    commands.extend(
        get_palette_shortcuts()
            .iter()
            .map(|shortcut| PalleteCommand {
                label: shortcut.label,
                hint: CommandHint::Shortcut(shortcut.keys.clone()),
                action: shortcut.target.to_action(),
            }),
    );

    commands.into()
}
