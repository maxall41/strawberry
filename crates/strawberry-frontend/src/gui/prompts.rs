#![expect(
    clippy::future_not_send,
    reason = "Native dialogs run on GPUI's main-thread window context"
)]

use gpui::{AsyncWindowContext, PromptLevel};
use strawberry_types::{DraftResolution, ExportScope, InputChangeConfirmation, Shape};

/// How the user chose to load several images.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportChoice {
    /// Place the images as the channels of one image.
    Channels,
    /// Place the images along Z.
    Stack,
    /// Place the images by parsing their file names.
    Hyperstack,
}

/// Show a native choice dialog with a Cancel button; `None` means the user cancelled.
async fn choose<T: Copy>(
    cx: &mut AsyncWindowContext,
    level: PromptLevel,
    message: &str,
    detail: Option<&str>,
    options: &[(&str, T)],
) -> Option<T> {
    let labels: Vec<&str> = options
        .iter()
        .map(|(label, _)| *label)
        .chain(["Cancel"])
        .collect();
    let answer = cx.prompt(level, message, detail, &labels).await.ok()?;
    options.get(answer).map(|(_, value)| *value)
}

/// Show a native confirmation dialog with a destructive or primary action and Cancel.
async fn confirm(
    cx: &mut AsyncWindowContext,
    level: PromptLevel,
    message: &str,
    detail: Option<&str>,
    confirm_label: &str,
) -> bool {
    choose(cx, level, message, detail, &[(confirm_label, ())])
        .await
        .is_some()
}

/// Ask whether several images load as the channels of one image, a stack, or a hyperstack.
pub async fn ask_image_arrangement(
    cx: &mut AsyncWindowContext,
    image_count: usize,
) -> Option<ImportChoice> {
    choose(
        cx,
        PromptLevel::Info,
        &format!("Load {image_count} images as channels, a stack, or a hyperstack?"),
        Some("Stacks have only one dimension. Hyperstacks have multiple dimensions."),
        &[
            ("Channels", ImportChoice::Channels),
            ("Stack", ImportChoice::Stack),
            ("Hyperstack", ImportChoice::Hyperstack),
        ],
    )
    .await
}

/// Ask whether to export the displayed image, every image, or, when `shape` has several
/// channels, the channels at the displayed position composited into one image.
pub async fn ask_export_scope(cx: &mut AsyncWindowContext, shape: Shape) -> Option<ExportScope> {
    let current = ("Current Image", ExportScope::CurrentView);
    let all = ("All Images", ExportScope::AllViews);
    let (message, options) = if shape.c > 1 {
        (
            "Export the current image, the composite of its channels, or all images?",
            vec![
                current,
                ("Composite Image", ExportScope::CompositeView),
                all,
            ],
        )
    } else {
        (
            "Export the current image or all images?",
            vec![current, all],
        )
    };
    choose(
        cx,
        PromptLevel::Info,
        message,
        Some("All images are saved as TIFF images in a ZIP archive."),
        &options,
    )
    .await
}

/// Ask the user to confirm discarding all manual annotations before loading new images.
pub async fn confirm_discard_annotations(cx: &mut AsyncWindowContext) -> bool {
    confirm(
        cx,
        PromptLevel::Warning,
        "Discard the current annotations?",
        Some("Opening a new image clears all manual annotations in this workspace."),
        "Discard and Open",
    )
    .await
}

/// Ask the user to confirm restarting for an update when unsaved manual annotations exist.
pub async fn confirm_restart_with_annotations(cx: &mut AsyncWindowContext) -> bool {
    confirm(
        cx,
        PromptLevel::Warning,
        "Restart Strawberry to finish updating?",
        Some("Unsaved manual annotations in this workspace will be discarded."),
        "Restart",
    )
    .await
}

/// Ask the user to confirm deleting a manual annotation layer with records or drafts.
pub async fn confirm_delete_layer(cx: &mut AsyncWindowContext, name: &str) -> bool {
    confirm(
        cx,
        PromptLevel::Warning,
        &format!("Delete {name}?"),
        Some("This deletes all annotations in the layer."),
        "Delete",
    )
    .await
}

/// Ask the user to confirm deleting a count type across all planes in the hyperstack.
pub async fn confirm_delete_count_type(cx: &mut AsyncWindowContext, name: &str) -> bool {
    confirm(
        cx,
        PromptLevel::Warning,
        &format!("Delete {name}?"),
        Some("This deletes all counts of this type across every plane."),
        "Delete",
    )
    .await
}

/// Ask whether draft trace segments should be committed or discarded before saving.
pub async fn ask_trace_draft_resolution(cx: &mut AsyncWindowContext) -> Option<DraftResolution> {
    choose(
        cx,
        PromptLevel::Info,
        "Save traces with drafts?",
        Some("Applies to drafts on all planes."),
        &[
            ("Commit Drafts and Save", DraftResolution::Commit),
            ("Discard Drafts and Save", DraftResolution::Discard),
        ],
    )
    .await
}

/// Ask the user to confirm resetting downstream tools whose input is about to change.
pub async fn confirm_input_change(
    cx: &mut AsyncWindowContext,
    confirmation: &InputChangeConfirmation,
) -> bool {
    let (message, detail) = match confirmation.affected.as_slice() {
        [tool] => (
            format!("Reset {}?", tool.label),
            format!(
                "Changing its input discards {} in {}.",
                tool.impact, tool.label
            ),
        ),
        tools => {
            let summary: Vec<_> = tools
                .iter()
                .map(|tool| format!("{} ({})", tool.label, tool.impact))
                .collect();
            (
                "Reset affected tools?".to_owned(),
                format!(
                    "Changing their input discards state in: {}.",
                    summary.join(", ")
                ),
            )
        }
    };
    confirm(
        cx,
        PromptLevel::Warning,
        &message,
        Some(&detail),
        "Reset and Continue",
    )
    .await
}
