use crate::gui::actions::actions;
use std::rc::Rc;

use gpui::{Action, App, AppContext, Entity, Focusable, Render, SharedString};
use strawberry_types::{BackendToolType, CommandSender, ToolFrontend, ToolId};

use crate::gui::sidebar::{PanelFactory, ToolPanel, ToolRegistration, ToolSidebar};
use crate::shortcuts::{SHORTCUTS, ShortcutAction, format_key_sequence};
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

actions!([
    AutomaticSegmentationSettings,
    CompositorSettings,
    ContrastSettings,
    CounterSettings,
    DifferenceOfGaussiansSettings,
    GaussianBlurSettings,
    GrayscaleSettings,
    ThresholdSettings,
    LocalMaximaSettings,
    MorphologySettings,
    ObjectSizeFilterSettings,
    RollingBallSettings,
    WatershedSettings,
    ManagerSettings,
    AnnotationSettings,
    DecomposerSettings,
    SobelSettings,
    ZStackSettings,
]);

/// The right-aligned text on a palette row: e.g., "Tool" or keyboard shortcut
pub enum CommandHint {
    /// A key sequence in GPUI's syntax, e.g. "cmd-k p s".
    Shortcut(&'static str),
    /// A grouping label, e.g. "Tool".
    Category(&'static str),
}

impl CommandHint {
    /// Return the text shown at the end of the palette row, formatting a key sequence as glyphs.
    pub fn label(&self) -> SharedString {
        match self {
            Self::Shortcut(keys) => format_key_sequence(keys),
            Self::Category(text) => SharedString::new_static(text),
        }
    }
}

pub struct PalleteCommand {
    pub label: &'static str,
    pub hint: CommandHint,
    pub action: Box<dyn Action>,
}

/// Registers a tool kind with the sidebar, binds its add-tool action, and returns its palette
/// command; `factory` builds the tool's controls, or is `None` for a tool without any.
fn register_tool_kind<A: Action>(
    cx: &mut App,
    sidebar: &Entity<ToolSidebar>,
    action: A,
    kind: BackendToolType,
    factory: Option<PanelFactory>,
) -> PalleteCommand {
    let label = kind.get_label();
    sidebar.update(cx, |sidebar, _| {
        sidebar.register(ToolRegistration::new(kind.clone(), factory));
    });
    let sidebar = sidebar.downgrade();
    cx.on_action(move |_: &A, cx| {
        let _ = sidebar.update(cx, |sidebar, cx| sidebar.add_tool(&kind, cx));
    });

    PalleteCommand {
        label,
        hint: CommandHint::Category("Add tool"),
        action: Box::new(action),
    }
}

/// Registers a tool kind whose lazily initialized view holds its controls.
fn register_tool<T, A>(
    cx: &mut App,
    sidebar: &Entity<ToolSidebar>,
    action: A,
    kind: BackendToolType,
    view_sender: CommandSender,
    constructor: impl Fn(ToolId, CommandSender, &App) -> T + 'static,
) -> PalleteCommand
where
    T: ToolFrontend + FrontendMessageHandler + Render + Focusable + 'static,
    A: Action,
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
    register_tool_kind(cx, sidebar, action, kind, Some(factory))
}

/// Installs every action handler and returns the palette's command list.
#[expect(
    clippy::too_many_lines,
    reason = "Keep declarative GPUI layout and its event bindings together"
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
            CompositorSettings,
            BackendToolType::Compositor,
            tx.clone(),
            CompositorView::new,
        ),
        register_tool(
            cx,
            sidebar,
            ContrastSettings,
            BackendToolType::Contrast,
            tx.clone(),
            ContrastView::new,
        ),
        register_tool_kind(cx, sidebar, CounterSettings, BackendToolType::Counter, None),
        register_tool(
            cx,
            sidebar,
            GaussianBlurSettings,
            BackendToolType::GaussianBlur,
            tx.clone(),
            GaussianBlurView::new,
        ),
        register_tool(
            cx,
            sidebar,
            DifferenceOfGaussiansSettings,
            BackendToolType::DifferenceOfGaussians,
            tx.clone(),
            DifferenceOfGaussiansView::new,
        ),
        register_tool_kind(
            cx,
            sidebar,
            GrayscaleSettings,
            BackendToolType::Grayscale,
            None,
        ),
        register_tool(
            cx,
            sidebar,
            ThresholdSettings,
            BackendToolType::Threshold,
            tx.clone(),
            ThresholdView::new,
        ),
        register_tool(
            cx,
            sidebar,
            LocalMaximaSettings,
            BackendToolType::LocalMaxima,
            tx.clone(),
            LocalMaximaView::new,
        ),
        register_tool(
            cx,
            sidebar,
            MorphologySettings,
            BackendToolType::Morphology,
            tx.clone(),
            MorphologyView::new,
        ),
        register_tool(
            cx,
            sidebar,
            RollingBallSettings,
            BackendToolType::RollingBall,
            tx.clone(),
            RollingBallView::new,
        ),
        register_tool(
            cx,
            sidebar,
            ObjectSizeFilterSettings,
            BackendToolType::ObjectSizeFilter,
            tx.clone(),
            ObjectSizeFilterView::new,
        ),
        register_tool(
            cx,
            sidebar,
            AutomaticSegmentationSettings,
            BackendToolType::AutomaticSegmentation,
            tx.clone(),
            AutomaticSegmentationView::new,
        ),
        register_tool(
            cx,
            sidebar,
            WatershedSettings,
            BackendToolType::Watershed,
            tx.clone(),
            WatershedView::new,
        ),
        register_tool(
            cx,
            sidebar,
            DecomposerSettings,
            BackendToolType::Decomposer,
            tx.clone(),
            DecomposerView::new,
        ),
        register_tool(
            cx,
            sidebar,
            SobelSettings,
            BackendToolType::Sobel,
            tx.clone(),
            SobelView::new,
        ),
        register_tool(
            cx,
            sidebar,
            ZStackSettings,
            BackendToolType::ZStack,
            tx,
            ZStackView::new,
        ),
    ];

    commands.extend(
        SHORTCUTS
            .iter()
            .filter(|shortcut| shortcut.in_palette)
            .filter_map(|shortcut| match shortcut.action {
                ShortcutAction::Single(build) => Some(PalleteCommand {
                    label: shortcut.label,
                    hint: CommandHint::Shortcut(shortcut.keys),
                    action: build(),
                }),
                ShortcutAction::Numbered(_) => None,
            }),
    );

    commands.into()
}
