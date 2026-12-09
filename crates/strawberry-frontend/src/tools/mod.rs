use std::rc::Rc;
use std::sync::{Arc, RwLock};

use gpui::{App, AppContext, Context, Entity, Focusable, Render, Window};

pub mod base;

pub use base::ToolBase;
use strawberry_types::{BackendToolType, CommandSender, ToolFrontend, ToolId, ToolState};

use crate::gui::sidebar::{PanelFactory, ToolPanel, ToolRegistration, ToolSidebar};
use automatic_segmentation::AutomaticSegmentationView;
use compositor::CompositorView;
use contrast::ContrastView;
use decomposer::DecomposerView;
use difference_of_gaussians::DifferenceOfGaussiansView;
use gaussian_blur::GaussianBlurView;
use local_maxima::LocalMaximaView;
use morphology::MorphologyView;
use object_size_filter::ObjectSizeFilterView;
use rolling_ball::RollingBallView;
use sobel::SobelView;
use threshold::ThresholdView;
use watershed::WatershedView;
use z_stack::ZStackView;

pub mod compositor;
pub mod contrast;
pub mod decomposer;
pub mod difference_of_gaussians;
pub mod gaussian_blur;
pub mod local_maxima;
pub mod morphology;
pub mod object_size_filter;
pub mod rolling_ball;
pub mod sobel;
pub mod threshold;
pub mod watershed;
pub mod z_stack;

pub trait FrontendMessageHandler: Sized + 'static {
    type State: Clone + PartialEq + Send + Sync + 'static;

    /// Get the state Arc
    fn state_arc(&self) -> Arc<RwLock<Self::State>>;

    /// Get the base (immutable)
    fn base(&self) -> &ToolBase;

    /// Get the base (mutable)
    fn base_mut(&mut self) -> &mut ToolBase;

    /// Extract tool-specific state from `ToolState` enum
    fn extract_state(tool_state: ToolState) -> Option<Self::State>;

    /// Called when state changes (before cx.notify)
    /// Default: does nothing extra
    fn on_state_changed(&mut self, _new_state: &Self::State, _cx: &mut Context<Self>) {}
}

/// Watch backend tool state and refresh the view when settings change.
pub fn spawn_message_processor<V: FrontendMessageHandler>(
    view: &mut V,
    window: &Window,
    cx: &Context<V>,
) {
    if view.base().processor_spawned {
        return;
    }
    let Some(subscription) = view.base_mut().subscription.take() else {
        return;
    };
    view.base_mut().processor_spawned = true;
    let state = view.state_arc();
    cx.spawn_in(window, async move |this, cx| {
        let Ok(Some(mut receiver)) = subscription.await else {
            return;
        };
        loop {
            let tool_state = receiver.borrow_and_update().clone();
            if let Some(new_state) = V::extract_state(tool_state)
                && this
                    .update(cx, |view, cx| {
                        let mut locked = state
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *locked = new_state.clone();
                        drop(locked);
                        view.on_state_changed(&new_state, cx);
                        cx.notify();
                    })
                    .is_err()
            {
                break;
            }
            if receiver.changed().await.is_err() {
                break;
            }
        }
    })
    .detach();
}
pub mod automatic_segmentation;

/// Register a tool kind with the sidebar; `factory` builds its controls, or is `None` for a tool
/// without dedicated controls.
fn register_tool_kind(
    cx: &mut App,
    sidebar: &Entity<ToolSidebar>,
    kind: BackendToolType,
    factory: Option<PanelFactory>,
) {
    sidebar.update(cx, |sidebar, _| {
        sidebar.register(ToolRegistration::new(kind, factory));
    });
}

/// Register a tool kind whose lazily initialized view holds its controls.
fn register_tool<T>(
    cx: &mut App,
    sidebar: &Entity<ToolSidebar>,
    kind: BackendToolType,
    view_sender: CommandSender,
    constructor: impl Fn(ToolId, CommandSender, &App) -> T + 'static,
) where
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
    register_tool_kind(cx, sidebar, kind, Some(factory));
}

/// Register every tool kind on the pipeline sidebar.
pub fn register_tools(cx: &mut App, sidebar: &Entity<ToolSidebar>, tx: CommandSender) {
    register_tool(
        cx,
        sidebar,
        BackendToolType::Compositor,
        tx.clone(),
        CompositorView::new,
    );
    register_tool(
        cx,
        sidebar,
        BackendToolType::Contrast,
        tx.clone(),
        ContrastView::new,
    );
    register_tool_kind(cx, sidebar, BackendToolType::Counter, None);
    register_tool(
        cx,
        sidebar,
        BackendToolType::GaussianBlur,
        tx.clone(),
        GaussianBlurView::new,
    );
    register_tool(
        cx,
        sidebar,
        BackendToolType::DifferenceOfGaussians,
        tx.clone(),
        DifferenceOfGaussiansView::new,
    );
    register_tool_kind(cx, sidebar, BackendToolType::Grayscale, None);
    register_tool(
        cx,
        sidebar,
        BackendToolType::Threshold,
        tx.clone(),
        ThresholdView::new,
    );
    register_tool(
        cx,
        sidebar,
        BackendToolType::LocalMaxima,
        tx.clone(),
        LocalMaximaView::new,
    );
    register_tool(
        cx,
        sidebar,
        BackendToolType::Morphology,
        tx.clone(),
        MorphologyView::new,
    );
    register_tool(
        cx,
        sidebar,
        BackendToolType::RollingBall,
        tx.clone(),
        RollingBallView::new,
    );
    register_tool(
        cx,
        sidebar,
        BackendToolType::ObjectSizeFilter,
        tx.clone(),
        ObjectSizeFilterView::new,
    );
    register_tool(
        cx,
        sidebar,
        BackendToolType::AutomaticSegmentation,
        tx.clone(),
        AutomaticSegmentationView::new,
    );
    register_tool(
        cx,
        sidebar,
        BackendToolType::Watershed,
        tx.clone(),
        WatershedView::new,
    );
    register_tool(
        cx,
        sidebar,
        BackendToolType::Decomposer,
        tx.clone(),
        DecomposerView::new,
    );
    register_tool(
        cx,
        sidebar,
        BackendToolType::Sobel,
        tx.clone(),
        SobelView::new,
    );
    register_tool(cx, sidebar, BackendToolType::ZStack, tx, ZStackView::new);
}
