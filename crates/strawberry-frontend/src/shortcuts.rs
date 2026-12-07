use std::{collections::HashMap, ops::RangeInclusive, rc::Rc, sync::OnceLock};

use gpui::{
    Action, App, DummyKeyboardMapper, KeyBinding, KeyBindingContextPredicate, Keystroke,
    SharedString,
};
use strawberry_types::{AnnotationLayerKind, BackendToolType, Dimension, ManualAnnotationTool};

use crate::gui::{actions::actions, tool_panel::ListDirection, workspace::SidebarTab};

actions!([Quit, ToggleCommandPalette]);

/// A workspace-scoped shortcut dispatched through the active window.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Action)]
#[action(no_json)]
pub struct AppShortcut {
    pub command: ShortcutCommand,
}

/// A command routed through the workspace root to its owning component.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ShortcutCommand {
    View(ViewCommand),
    Hyperstack(HyperstackCommand),
    Pipeline(PipelineShortcut),
    Annotation(AnnotationShortcut),
}

/// Workspace-level file, viewport, and sidebar tab commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ViewCommand {
    OpenFile,
    SaveImage,
    ZoomIn,
    ZoomOut,
    ZoomFit,
    ToggleSidebar,
    ShowTab(SidebarTab),
}

impl ViewCommand {
    /// Wrap this command as a GPUI action.
    #[must_use]
    pub const fn into_action(self) -> AppShortcut {
        AppShortcut {
            command: ShortcutCommand::View(self),
        }
    }
}

/// Hyperstack navigation commands handled by `HyperstackBar`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HyperstackCommand {
    StepView {
        dimension: Dimension,
        direction: ListDirection,
    },
}

/// Pipeline stack commands handled by `ToolSidebar`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PipelineShortcut {
    Save,
    Open,
    AddTool(BackendToolType),
    OpenAddMenu,
    RemoveSelected,
    SelectAdjacent(ListDirection),
    SelectAt(usize),
    ToggleEnabled,
    ToggleInputChannel(usize),
    ToggleCompositeChannel(usize),
}

impl PipelineShortcut {
    /// Wrap this command as a GPUI action.
    #[must_use]
    pub const fn into_action(self) -> AppShortcut {
        AppShortcut {
            command: ShortcutCommand::Pipeline(self),
        }
    }
}

/// Annotation layer, count, and trace commands handled by `AnnotationPanel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnnotationShortcut {
    NavigateCounts { forward: bool },
    Save,
    Load,
    SelectAdjacentLayer(ListDirection),
    ToggleLayerVisibility,
    RenameLayer,
    ConvertToManual,
    CreateLayer(AnnotationLayerKind),
    DeleteLayer,
    SetMode(ManualAnnotationTool),
    DeleteReviewedCount,
    AddCountType,
    SelectCountTypeAt(usize),
    CommitPath,
    DeleteLastDraftSegment,
}

impl AnnotationShortcut {
    /// Wrap this command as a GPUI action.
    #[must_use]
    pub const fn into_action(self) -> AppShortcut {
        AppShortcut {
            command: ShortcutCommand::Annotation(self),
        }
    }
}

/// Any action target that can be bound in the shortcut tree and looked up for display.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ShortcutTarget {
    Quit,
    ToggleCommandPalette,
    Command(ShortcutCommand),
}

impl ShortcutTarget {
    /// Convert this target into its boxed GPUI action.
    #[must_use]
    pub fn to_action(&self) -> Box<dyn Action> {
        match self {
            Self::Quit => Box::new(Quit),
            Self::ToggleCommandPalette => Box::new(ToggleCommandPalette),
            Self::Command(command) => Box::new(AppShortcut {
                command: command.clone(),
            }),
        }
    }
}

impl From<ShortcutCommand> for ShortcutTarget {
    /// Wrap a workspace command as a lookup target.
    fn from(command: ShortcutCommand) -> Self {
        Self::Command(command)
    }
}

impl From<ViewCommand> for ShortcutTarget {
    /// Wrap a view command as a lookup target.
    fn from(command: ViewCommand) -> Self {
        Self::Command(ShortcutCommand::View(command))
    }
}

impl From<PipelineShortcut> for ShortcutTarget {
    /// Wrap a pipeline command as a lookup target.
    fn from(command: PipelineShortcut) -> Self {
        Self::Command(ShortcutCommand::Pipeline(command))
    }
}

impl From<AnnotationShortcut> for ShortcutTarget {
    /// Wrap an annotation command as a lookup target.
    fn from(command: AnnotationShortcut) -> Self {
        Self::Command(ShortcutCommand::Annotation(command))
    }
}

/// One key the pending-sequence overlay offers next, with what it does or which group it opens.
pub struct NextKey {
    pub key: SharedString,
    pub label: SharedString,
}

/// Overlay header and next-key choices for a pending keystroke prefix.
pub struct PendingGroup {
    pub label: SharedString,
    pub next: Vec<NextKey>,
}

/// Metadata for a shortcut exposed in the command palette.
pub struct PaletteShortcut {
    pub label: &'static str,
    pub keys: SharedString,
    pub target: ShortcutTarget,
}

/// Precomputed lookup tables derived once from `SHORTCUT_TREE`.
struct ShortcutIndex {
    keys_by_target: HashMap<ShortcutTarget, SharedString>,
    palette_entries: Vec<PaletteShortcut>,
    pending_groups: HashMap<Vec<String>, PendingGroup>,
}

/// Leader-sequence bindings, unlike `Quit`, stay out of the hyperstack importer so its code
/// editor keeps every keystroke.
const SHORTCUT_CONTEXT: Option<&str> = Some("!HyperstackImporter");
/// Bare arrow keys keep moving the cursor in text fields.
const REVIEW_CONTEXT: Option<&str> = Some("!TextInput && !HyperstackImporter");
/// The digits a numbered shortcut accepts after its group's keys.
const SHORTCUT_DIGITS: RangeInclusive<usize> = 1..=9;

/// A node in the hierarchical shortcut definition tree.
enum ShortcutNode {
    Leaf {
        keys: &'static str,
        label: &'static str,
        target: ShortcutTarget,
        in_palette: bool,
        context: Option<&'static str>,
    },
    Numbered {
        label: &'static str,
        build: fn(usize) -> ShortcutCommand,
        context: Option<&'static str>,
    },
    Group {
        keys: &'static str,
        label: &'static str,
        children: &'static [Self],
    },
}

impl ShortcutNode {
    /// Override the GPUI key-binding context predicate on a leaf or numbered shortcut.
    const fn set_context(self, context: Option<&'static str>) -> Self {
        match self {
            Self::Leaf {
                keys,
                label,
                target,
                in_palette,
                ..
            } => Self::Leaf {
                keys,
                label,
                target,
                in_palette,
                context,
            },
            Self::Numbered { label, build, .. } => Self::Numbered {
                label,
                build,
                context,
            },
            Self::Group { .. } => self,
        }
    }

    /// Omit a leaf shortcut from the command palette.
    const fn hide_from_palette(self) -> Self {
        match self {
            Self::Leaf {
                keys,
                label,
                target,
                context,
                ..
            } => Self::Leaf {
                keys,
                label,
                target,
                in_palette: false,
                context,
            },
            other => other,
        }
    }
}

/// Describe a shortcut bound outside the hyperstack importer and shown in the palette.
const fn leaf(keys: &'static str, label: &'static str, target: ShortcutTarget) -> ShortcutNode {
    ShortcutNode::Leaf {
        keys,
        label,
        target,
        in_palette: true,
        context: SHORTCUT_CONTEXT,
    }
}

/// Describe a view shortcut leaf.
const fn view_leaf(keys: &'static str, label: &'static str, command: ViewCommand) -> ShortcutNode {
    leaf(
        keys,
        label,
        ShortcutTarget::Command(ShortcutCommand::View(command)),
    )
}

/// Describe a hyperstack navigation shortcut leaf.
const fn hyperstack_leaf(
    keys: &'static str,
    label: &'static str,
    command: HyperstackCommand,
) -> ShortcutNode {
    leaf(
        keys,
        label,
        ShortcutTarget::Command(ShortcutCommand::Hyperstack(command)),
    )
}

/// Describe a pipeline shortcut leaf.
const fn pipeline_leaf(
    keys: &'static str,
    label: &'static str,
    command: PipelineShortcut,
) -> ShortcutNode {
    leaf(
        keys,
        label,
        ShortcutTarget::Command(ShortcutCommand::Pipeline(command)),
    )
}

/// Describe an annotation shortcut leaf.
const fn annotation_leaf(
    keys: &'static str,
    label: &'static str,
    command: AnnotationShortcut,
) -> ShortcutNode {
    leaf(
        keys,
        label,
        ShortcutTarget::Command(ShortcutCommand::Annotation(command)),
    )
}

/// Describe a shortcut followed by a digit from 1 to 9; the palette cannot offer it.
const fn numbered(label: &'static str, build: fn(usize) -> ShortcutCommand) -> ShortcutNode {
    ShortcutNode::Numbered {
        label,
        build,
        context: SHORTCUT_CONTEXT,
    }
}

/// Describe a keystroke prefix that opens a group of shortcuts.
const fn group(
    keys: &'static str,
    label: &'static str,
    children: &'static [ShortcutNode],
) -> ShortcutNode {
    ShortcutNode::Group {
        keys,
        label,
        children,
    }
}

const TOOL_CHANNEL_SHORTCUTS: &[ShortcutNode] =
    &[numbered("Toggle Tool Input Channel", |channel| {
        ShortcutCommand::Pipeline(PipelineShortcut::ToggleInputChannel(channel))
    })];

const COMPOSITE_CHANNEL_SHORTCUTS: &[ShortcutNode] =
    &[numbered("Toggle Composite Channel", |channel| {
        ShortcutCommand::Pipeline(PipelineShortcut::ToggleCompositeChannel(channel))
    })];

const PIPELINE_SHORTCUTS: &[ShortcutNode] = &[
    pipeline_leaf("s", "Save Pipeline", PipelineShortcut::Save),
    pipeline_leaf("o", "Open Pipeline", PipelineShortcut::Open),
    pipeline_leaf(
        "]",
        "Select Next Tool",
        PipelineShortcut::SelectAdjacent(ListDirection::Down),
    ),
    pipeline_leaf(
        "[",
        "Select Previous Tool",
        PipelineShortcut::SelectAdjacent(ListDirection::Up),
    ),
    pipeline_leaf("a", "Add Tool", PipelineShortcut::OpenAddMenu),
    pipeline_leaf(
        "d",
        "Remove Selected Tool",
        PipelineShortcut::RemoveSelected,
    ),
    numbered("Select Tool", |index| {
        ShortcutCommand::Pipeline(PipelineShortcut::SelectAt(index))
    }),
    pipeline_leaf("e", "Toggle Selected Tool", PipelineShortcut::ToggleEnabled),
    group("c", "Tool Input Channels", TOOL_CHANNEL_SHORTCUTS),
    group("v", "Composite Channels", COMPOSITE_CHANNEL_SHORTCUTS),
];

const ANNOTATION_SHORTCUTS: &[ShortcutNode] = &[
    annotation_leaf("s", "Save Annotations", AnnotationShortcut::Save),
    annotation_leaf("o", "Load Annotations", AnnotationShortcut::Load),
    annotation_leaf(
        "]",
        "Select Next Layer",
        AnnotationShortcut::SelectAdjacentLayer(ListDirection::Down),
    ),
    annotation_leaf(
        "[",
        "Select Previous Layer",
        AnnotationShortcut::SelectAdjacentLayer(ListDirection::Up),
    ),
    annotation_leaf(
        "v",
        "Toggle Layer Visibility",
        AnnotationShortcut::ToggleLayerVisibility,
    ),
    annotation_leaf("r", "Rename Layer", AnnotationShortcut::RenameLayer),
    annotation_leaf(
        "m",
        "Convert Layer to Manual",
        AnnotationShortcut::ConvertToManual,
    ),
    annotation_leaf(
        "c",
        "New Count Layer",
        AnnotationShortcut::CreateLayer(AnnotationLayerKind::Counts),
    ),
    annotation_leaf(
        "t",
        "New Trace Layer",
        AnnotationShortcut::CreateLayer(AnnotationLayerKind::Traces),
    ),
    annotation_leaf("d", "Delete Layer", AnnotationShortcut::DeleteLayer),
];

const COUNT_SHORTCUTS: &[ShortcutNode] = &[
    annotation_leaf(
        "p",
        "Place Counts",
        AnnotationShortcut::SetMode(ManualAnnotationTool::PlaceCount),
    ),
    annotation_leaf(
        "d",
        "Delete Counts",
        AnnotationShortcut::SetMode(ManualAnnotationTool::DeleteCount),
    ),
    annotation_leaf(
        "l",
        "Lasso Delete Counts",
        AnnotationShortcut::SetMode(ManualAnnotationTool::LassoCounts),
    ),
    annotation_leaf(
        "x",
        "Delete Reviewed Count",
        AnnotationShortcut::DeleteReviewedCount,
    ),
    annotation_leaf("a", "Add Count Type", AnnotationShortcut::AddCountType),
    numbered("Select Count Type", |index| {
        ShortcutCommand::Annotation(AnnotationShortcut::SelectCountTypeAt(index))
    }),
];

const TRACE_SHORTCUTS: &[ShortcutNode] = &[
    annotation_leaf(
        "s",
        "Smart Trace",
        AnnotationShortcut::SetMode(ManualAnnotationTool::SmartTrace),
    ),
    annotation_leaf("c", "Commit Path", AnnotationShortcut::CommitPath),
    annotation_leaf(
        "z",
        "Delete Last Segment",
        AnnotationShortcut::DeleteLastDraftSegment,
    ),
];

const VIEW_SHORTCUTS: &[ShortcutNode] = &[
    view_leaf("f", "Fit Image to View", ViewCommand::ZoomFit),
    view_leaf("=", "Zoom In", ViewCommand::ZoomIn),
    view_leaf("-", "Zoom Out", ViewCommand::ZoomOut),
    hyperstack_leaf(
        "]",
        "Next Channel",
        HyperstackCommand::StepView {
            dimension: Dimension::C,
            direction: ListDirection::Down,
        },
    ),
    hyperstack_leaf(
        "[",
        "Previous Channel",
        HyperstackCommand::StepView {
            dimension: Dimension::C,
            direction: ListDirection::Up,
        },
    ),
    view_leaf("b", "Toggle Sidebar", ViewCommand::ToggleSidebar),
    view_leaf(
        "p",
        "Show Pipeline",
        ViewCommand::ShowTab(SidebarTab::Pipeline),
    ),
    view_leaf(
        "a",
        "Show Annotations",
        ViewCommand::ShowTab(SidebarTab::Annotations),
    ),
];

const LEADER_SHORTCUTS: &[ShortcutNode] = &[
    group("p", "Pipeline", PIPELINE_SHORTCUTS),
    group("a", "Annotations", ANNOTATION_SHORTCUTS),
    group("c", "Counts", COUNT_SHORTCUTS),
    group("t", "Traces", TRACE_SHORTCUTS),
    group("v", "View", VIEW_SHORTCUTS),
];

/// Every application shortcut, organized by prefix group. No expanded sequence may be a prefix
/// of another, so a typed prefix waits for its next key instead of timing out.
const SHORTCUT_TREE: &[ShortcutNode] = &[
    leaf("cmd-q", "Quit", ShortcutTarget::Quit).set_context(None),
    leaf(
        "cmd-p",
        "Command Palette",
        ShortcutTarget::ToggleCommandPalette,
    )
    .hide_from_palette(),
    view_leaf("cmd-o", "Load Images", ViewCommand::OpenFile),
    view_leaf("cmd-s", "Save Image", ViewCommand::SaveImage),
    annotation_leaf(
        "left",
        "Previous Count",
        AnnotationShortcut::NavigateCounts { forward: false },
    )
    .set_context(REVIEW_CONTEXT),
    annotation_leaf(
        "right",
        "Next Count",
        AnnotationShortcut::NavigateCounts { forward: true },
    )
    .set_context(REVIEW_CONTEXT),
    group("cmd-k", "Shortcuts", LEADER_SHORTCUTS),
];

static SHORTCUT_INDEX: OnceLock<ShortcutIndex> = OnceLock::new();

/// Split a key sequence into keystrokes normalized the way GPUI reports typed keys.
fn split_key_sequence(keys: &str) -> Vec<String> {
    keys.split_whitespace()
        .map(|token| Keystroke::parse(token).map_or_else(|_| token.to_owned(), |k| k.unparse()))
        .collect()
}

/// Format one keystroke in GPUI's syntax as macOS glyphs, e.g. `"cmd-k"` as `"⌘K"`.
fn format_keystroke(keystroke: &str) -> String {
    Keystroke::parse(keystroke).map_or_else(|_| keystroke.to_owned(), |k| k.to_string())
}

/// Format a key sequence in GPUI's syntax for display, e.g. `"cmd-k p s"` as `"⌘K P S"`.
fn format_key_sequence(keys: &str) -> SharedString {
    keys.split_whitespace()
        .map(format_keystroke)
        .collect::<Vec<_>>()
        .join(" ")
        .into()
}

/// Join a key prefix and suffix with a space when the prefix is non-empty.
fn join_key_sequence(prefix: &str, keys: &str) -> String {
    if prefix.is_empty() {
        keys.to_owned()
    } else {
        format!("{prefix} {keys}")
    }
}

/// Format the digit range accepted by numbered shortcuts, e.g. `"1–9"`.
fn format_digit_range() -> SharedString {
    format!("{}–{}", SHORTCUT_DIGITS.start(), SHORTCUT_DIGITS.end()).into()
}

/// Populate the precomputed shortcut lookup tables from a slice of tree nodes.
fn collect_index_nodes(
    nodes: &[ShortcutNode],
    prefix_keys: &[String],
    prefix_display: &[String],
    index: &mut ShortcutIndex,
) {
    for node in nodes {
        match node {
            ShortcutNode::Leaf {
                keys,
                label,
                target,
                in_palette,
                ..
            } => {
                let leaf_display: Vec<String> =
                    keys.split_whitespace().map(format_keystroke).collect();
                let full_display: SharedString =
                    [prefix_display, &leaf_display].concat().join(" ").into();
                index
                    .keys_by_target
                    .insert(target.clone(), full_display.clone());
                if *in_palette {
                    index.palette_entries.push(PaletteShortcut {
                        label,
                        keys: full_display,
                        target: target.clone(),
                    });
                }
            }
            ShortcutNode::Numbered { .. } => {}
            ShortcutNode::Group {
                keys,
                label,
                children,
            } => {
                let group_keys = split_key_sequence(keys);
                let group_display: Vec<String> =
                    keys.split_whitespace().map(format_keystroke).collect();
                let next_prefix = [prefix_keys, &group_keys].concat();
                let next_display = [prefix_display, &group_display].concat();
                let next = build_next_keys(children);
                index.pending_groups.insert(
                    next_prefix.clone(),
                    PendingGroup {
                        label: SharedString::new_static(label),
                        next,
                    },
                );
                collect_index_nodes(children, &next_prefix, &next_display, index);
            }
        }
    }
}

/// Build the pending-overlay entries offered directly beneath a group.
fn build_next_keys(children: &[ShortcutNode]) -> Vec<NextKey> {
    children
        .iter()
        .map(|child| match child {
            ShortcutNode::Leaf { keys, label, .. } => NextKey {
                key: format_key_sequence(keys),
                label: SharedString::new_static(label),
            },
            ShortcutNode::Numbered { label, .. } => NextKey {
                key: format_digit_range(),
                label: SharedString::new_static(label),
            },
            ShortcutNode::Group { keys, label, .. } => NextKey {
                key: format_key_sequence(keys),
                label: format!("{label}…").into(),
            },
        })
        .collect()
}

/// Return the lazily initialized shortcut index.
fn get_shortcut_index() -> &'static ShortcutIndex {
    SHORTCUT_INDEX.get_or_init(|| {
        let mut index = ShortcutIndex {
            keys_by_target: HashMap::new(),
            palette_entries: Vec::new(),
            pending_groups: HashMap::new(),
        };
        collect_index_nodes(SHORTCUT_TREE, &[], &[], &mut index);
        index
    })
}

/// Parse one shortcut's binding and record its normalized sequence for prefix validation.
fn push_binding(
    keys: &str,
    action: Box<dyn Action>,
    context: Option<&str>,
    bindings: &mut Vec<KeyBinding>,
    sequences: &mut Vec<Vec<String>>,
) {
    let predicate = match context.map(KeyBindingContextPredicate::parse).transpose() {
        Ok(predicate) => predicate.map(Rc::new),
        Err(error) => {
            eprintln!("Invalid context for shortcut {keys:?}: {error}");
            return;
        }
    };
    match KeyBinding::load(keys, action, predicate, false, None, &DummyKeyboardMapper) {
        Ok(binding) => bindings.push(binding),
        Err(error) => eprintln!("Invalid shortcut {keys:?}: {error}"),
    }
    sequences.push(split_key_sequence(keys));
}

/// Recursively expand the shortcut tree into GPUI key bindings.
fn collect_bindings(
    nodes: &[ShortcutNode],
    prefix: &str,
    bindings: &mut Vec<KeyBinding>,
    sequences: &mut Vec<Vec<String>>,
) {
    for node in nodes {
        match node {
            ShortcutNode::Leaf {
                keys,
                target,
                context,
                ..
            } => {
                let full_keys = join_key_sequence(prefix, keys);
                push_binding(
                    &full_keys,
                    target.to_action(),
                    *context,
                    bindings,
                    sequences,
                );
            }
            ShortcutNode::Numbered { build, context, .. } => {
                for digit in SHORTCUT_DIGITS {
                    let full_keys = join_key_sequence(prefix, &digit.to_string());
                    let action = Box::new(AppShortcut {
                        command: build(digit.saturating_sub(1)),
                    });
                    push_binding(&full_keys, action, *context, bindings, sequences);
                }
            }
            ShortcutNode::Group { keys, children, .. } => {
                let next_prefix = join_key_sequence(prefix, keys);
                collect_bindings(children, &next_prefix, bindings, sequences);
            }
        }
    }
}

/// Bind every shortcut in the tree, checking in debug builds that sequences stay prefix-free.
pub fn bind_shortcuts(cx: &mut App) {
    let _ = get_shortcut_index();
    let mut bindings = Vec::new();
    let mut sequences = Vec::new();
    collect_bindings(SHORTCUT_TREE, "", &mut bindings, &mut sequences);
    debug_assert!(
        sequences.iter().enumerate().all(|(i, sequence)| {
            sequences
                .iter()
                .skip(i.saturating_add(1))
                .all(|other| !sequence.starts_with(other) && !other.starts_with(sequence))
        }),
        "shortcut sequences must be unique and prefix-free"
    );
    cx.bind_keys(bindings);
}

/// Return the formatted key sequence bound to a shortcut target, for labels and tooltips.
#[must_use]
pub fn get_shortcut_keys(target: impl Into<ShortcutTarget>) -> Option<SharedString> {
    get_shortcut_index()
        .keys_by_target
        .get(&target.into())
        .cloned()
}

/// Return every shortcut entry exposed in the command palette, in definition order.
#[must_use]
pub fn get_palette_shortcuts() -> &'static [PaletteShortcut] {
    &get_shortcut_index().palette_entries
}

/// Return the overlay group for a pending keystroke prefix, if one matches.
#[must_use]
pub fn get_pending_group(pending: &[Keystroke]) -> Option<&'static PendingGroup> {
    let typed: Vec<String> = pending.iter().map(Keystroke::unparse).collect();
    get_shortcut_index().pending_groups.get(&typed)
}
