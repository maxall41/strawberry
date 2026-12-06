use anyhow::{Result, ensure};
use strawberry_types::{CanvasTarget, ManualAnnotationTool, ToolId, ToolInput};

use super::tools::manager::ToolInstance;

/// Identifies which interactive subsystem owns an in-progress canvas gesture.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GestureOwner {
    Manual,
    Tool(ToolId),
}

/// Verify that the displayed view matches the geometry a labeling tool received as input.
pub fn validate_tool_canvas_target(tool: &ToolInstance, target: CanvasTarget) -> Result<()> {
    let matches = tool.get_input_geometry().is_some_and(|geometry| {
        geometry.grid == target.grid && geometry.contains_position(target.coordinates.position())
    });
    ensure!(
        matches,
        "Cannot edit labels on this view because the displayed image layout no longer matches the tool's input."
    );
    Ok(())
}

/// Resolve which subsystem should receive a canvas input event, updating `gesture_owner` as needed.
pub fn resolve_canvas_owner(
    gesture_owner: &mut Option<GestureOwner>,
    labeling_tool: Option<(ToolId, &ToolInstance)>,
    annotation_mode: Option<ManualAnnotationTool>,
    target: CanvasTarget,
    input: &ToolInput,
) -> Result<Option<GestureOwner>> {
    let owner = match input {
        ToolInput::InteractionStart(..) => {
            *gesture_owner = None;
            *gesture_owner = if let Some((id, tool)) = labeling_tool {
                validate_tool_canvas_target(tool, target)?;
                Some(GestureOwner::Tool(id))
            } else if annotation_mode == Some(ManualAnnotationTool::LassoCounts) {
                Some(GestureOwner::Manual)
            } else {
                None
            };
            *gesture_owner
        }
        ToolInput::InteractionMove(..) => *gesture_owner,
        ToolInput::InteractionEnd => gesture_owner.take(),
        ToolInput::HandleClick(..) if labeling_tool.is_none() && annotation_mode.is_some() => {
            Some(GestureOwner::Manual)
        }
        _ => None,
    };
    Ok(owner)
}
