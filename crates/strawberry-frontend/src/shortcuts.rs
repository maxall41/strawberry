use std::{collections::HashMap, ops::RangeInclusive, rc::Rc, sync::OnceLock};

use gpui::{
    Action, App, DummyKeyboardMapper, KeyBinding, KeyBindingContextPredicate, Keystroke,
    SharedString,
};
use strawberry_types::{AnnotationLayerKind, BackendToolType, Dimension, ManualAnnotationTool};

use crate::gui::{actions::actions, tool_panel::ListDirection, workspace::SidebarTab};

actions!([Quit, ToggleCommandPalette]);

/// Key context applied to text-entry widgets so bare navigation shortcuts stay inactive there.
pub const TEXT_INPUT_CONTEXT: &str = "TextInput";
/// Key context applied to the modal hyperstack importer so workspace shortcuts stay inactive.
pub const HYPERSTACK_IMPORTER_CONTEXT: &str = "HyperstackImporter";

/// A workspace-scoped shortcut dispatched through the active window.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Action)]
#[action(no_json)]
pub struct AppShortcut {
    pub command: ShortcutCommand,
}

impl AppShortcut {
    /// Wrap any workspace shortcut command as a GPUI action.
    #[must_use]
    pub fn new(command: impl Into<ShortcutCommand>) -> Self {
        Self {
            command: command.into(),
        }
    }
}

/// A command routed through the workspace root to its owning component.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ShortcutCommand {
    View(ViewShortcut),
    Hyperstack(HyperstackShortcut),
    Pipeline(PipelineShortcut),
    Annotation(AnnotationShortcut),
}

/// Workspace-level file, viewport, and sidebar tab shortcuts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ViewShortcut {
    OpenFile,
    SaveImage,
    ZoomIn,
    ZoomOut,
    ZoomFit,
    ToggleSidebar,
    ShowTab(SidebarTab),
}

/// Hyperstack navigation shortcuts handled by `HyperstackBar`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HyperstackShortcut {
    StepView {
        dimension: Dimension,
        direction: ListDirection,
    },
}

/// Pipeline stack shortcuts handled by `ToolSidebar`.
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
    ToggleChannel(usize),
}

/// Annotation layer, count, and trace shortcuts handled by `AnnotationPanel`.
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

impl From<ViewShortcut> for ShortcutCommand {
    /// Wrap a view shortcut as a workspace command.
    fn from(command: ViewShortcut) -> Self {
        Self::View(command)
    }
}

impl From<HyperstackShortcut> for ShortcutCommand {
    /// Wrap a hyperstack shortcut as a workspace command.
    fn from(command: HyperstackShortcut) -> Self {
        Self::Hyperstack(command)
    }
}

impl From<PipelineShortcut> for ShortcutCommand {
    /// Wrap a pipeline shortcut as a workspace command.
    fn from(command: PipelineShortcut) -> Self {
        Self::Pipeline(command)
    }
}

impl From<AnnotationShortcut> for ShortcutCommand {
    /// Wrap an annotation shortcut as a workspace command.
    fn from(command: AnnotationShortcut) -> Self {
        Self::Annotation(command)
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
            Self::Command(command) => Box::new(AppShortcut::new(command.clone())),
        }
    }
}

impl From<ShortcutCommand> for ShortcutTarget {
    /// Wrap a workspace command as a lookup target.
    fn from(command: ShortcutCommand) -> Self {
        Self::Command(command)
    }
}

impl From<ViewShortcut> for ShortcutTarget {
    /// Wrap a view shortcut as a lookup target.
    fn from(command: ViewShortcut) -> Self {
        Self::Command(command.into())
    }
}

impl From<HyperstackShortcut> for ShortcutTarget {
    /// Wrap a hyperstack shortcut as a lookup target.
    fn from(command: HyperstackShortcut) -> Self {
        Self::Command(command.into())
    }
}

impl From<PipelineShortcut> for ShortcutTarget {
    /// Wrap a pipeline shortcut as a lookup target.
    fn from(command: PipelineShortcut) -> Self {
        Self::Command(command.into())
    }
}

impl From<AnnotationShortcut> for ShortcutTarget {
    /// Wrap an annotation shortcut as a lookup target.
    fn from(command: AnnotationShortcut) -> Self {
        Self::Command(command.into())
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

/// Configuration for a concrete shortcut leaf in `SHORTCUT_TREE`.
struct LeafShortcut {
    keys: &'static str,
    label: &'static str,
    target: ShortcutTarget,
    in_palette: bool,
    context: Option<&'static str>,
}

impl LeafShortcut {
    /// Create a leaf shortcut bound outside the hyperstack importer and shown in the palette.
    const fn new(keys: &'static str, label: &'static str, target: ShortcutTarget) -> Self {
        Self {
            keys,
            label,
            target,
            in_palette: true,
            context: SHORTCUT_CONTEXT,
        }
    }

    /// Create a view shortcut leaf.
    const fn view(keys: &'static str, label: &'static str, command: ViewShortcut) -> Self {
        Self::new(
            keys,
            label,
            ShortcutTarget::Command(ShortcutCommand::View(command)),
        )
    }

    /// Create a hyperstack navigation shortcut leaf.
    const fn hyperstack(
        keys: &'static str,
        label: &'static str,
        command: HyperstackShortcut,
    ) -> Self {
        Self::new(
            keys,
            label,
            ShortcutTarget::Command(ShortcutCommand::Hyperstack(command)),
        )
    }

    /// Create a pipeline shortcut leaf.
    const fn pipeline(keys: &'static str, label: &'static str, command: PipelineShortcut) -> Self {
        Self::new(
            keys,
            label,
            ShortcutTarget::Command(ShortcutCommand::Pipeline(command)),
        )
    }

    /// Create an annotation shortcut leaf.
    const fn annotation(
        keys: &'static str,
        label: &'static str,
        command: AnnotationShortcut,
    ) -> Self {
        Self::new(
            keys,
            label,
            ShortcutTarget::Command(ShortcutCommand::Annotation(command)),
        )
    }

    /// Override the GPUI key-binding context predicate for this leaf.
    const fn with_context(mut self, context: Option<&'static str>) -> Self {
        self.context = context;
        self
    }

    /// Omit this leaf from the command palette.
    const fn hide_from_palette(mut self) -> Self {
        self.in_palette = false;
        self
    }

    /// Wrap this leaf as a node in the shortcut tree.
    const fn into_node(self) -> ShortcutNode {
        ShortcutNode::Leaf(self)
    }
}

/// A node in the hierarchical shortcut definition tree.
enum ShortcutNode {
    Leaf(LeafShortcut),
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

const TOOL_CHANNEL_SHORTCUTS: &[ShortcutNode] = &[numbered("Toggle Channel", |channel| {
    ShortcutCommand::Pipeline(PipelineShortcut::ToggleChannel(channel))
})];

const PIPELINE_SHORTCUTS: &[ShortcutNode] = &[
    LeafShortcut::pipeline("s", "Save Pipeline", PipelineShortcut::Save).into_node(),
    LeafShortcut::pipeline("o", "Open Pipeline", PipelineShortcut::Open).into_node(),
    LeafShortcut::pipeline(
        "]",
        "Select Next Tool",
        PipelineShortcut::SelectAdjacent(ListDirection::Down),
    )
    .into_node(),
    LeafShortcut::pipeline(
        "[",
        "Select Previous Tool",
        PipelineShortcut::SelectAdjacent(ListDirection::Up),
    )
    .into_node(),
    LeafShortcut::pipeline("a", "Add Tool", PipelineShortcut::OpenAddMenu).into_node(),
    LeafShortcut::pipeline(
        "d",
        "Remove Selected Tool",
        PipelineShortcut::RemoveSelected,
    )
    .into_node(),
    numbered("Select Tool", |index| {
        ShortcutCommand::Pipeline(PipelineShortcut::SelectAt(index))
    }),
    LeafShortcut::pipeline("e", "Toggle Selected Tool", PipelineShortcut::ToggleEnabled)
        .into_node(),
    group("c", "Toggle Channels", TOOL_CHANNEL_SHORTCUTS),
];

const ANNOTATION_SHORTCUTS: &[ShortcutNode] = &[
    LeafShortcut::annotation("s", "Save Annotations", AnnotationShortcut::Save).into_node(),
    LeafShortcut::annotation("o", "Load Annotations", AnnotationShortcut::Load).into_node(),
    LeafShortcut::annotation(
        "]",
        "Select Next Layer",
        AnnotationShortcut::SelectAdjacentLayer(ListDirection::Down),
    )
    .into_node(),
    LeafShortcut::annotation(
        "[",
        "Select Previous Layer",
        AnnotationShortcut::SelectAdjacentLayer(ListDirection::Up),
    )
    .into_node(),
    LeafShortcut::annotation(
        "v",
        "Toggle Layer Visibility",
        AnnotationShortcut::ToggleLayerVisibility,
    )
    .into_node(),
    LeafShortcut::annotation("r", "Rename Layer", AnnotationShortcut::RenameLayer).into_node(),
    LeafShortcut::annotation(
        "m",
        "Convert Layer to Manual",
        AnnotationShortcut::ConvertToManual,
    )
    .into_node(),
    LeafShortcut::annotation(
        "c",
        "New Count Layer",
        AnnotationShortcut::CreateLayer(AnnotationLayerKind::Counts),
    )
    .into_node(),
    LeafShortcut::annotation(
        "t",
        "New Trace Layer",
        AnnotationShortcut::CreateLayer(AnnotationLayerKind::Traces),
    )
    .into_node(),
    LeafShortcut::annotation("d", "Delete Layer", AnnotationShortcut::DeleteLayer).into_node(),
];

const COUNT_SHORTCUTS: &[ShortcutNode] = &[
    LeafShortcut::annotation(
        "p",
        "Place Counts",
        AnnotationShortcut::SetMode(ManualAnnotationTool::PlaceCount),
    )
    .into_node(),
    LeafShortcut::annotation(
        "d",
        "Delete Counts",
        AnnotationShortcut::SetMode(ManualAnnotationTool::DeleteCount),
    )
    .into_node(),
    LeafShortcut::annotation(
        "l",
        "Lasso Delete Counts",
        AnnotationShortcut::SetMode(ManualAnnotationTool::LassoCounts),
    )
    .into_node(),
    LeafShortcut::annotation(
        "x",
        "Delete Reviewed Count",
        AnnotationShortcut::DeleteReviewedCount,
    )
    .into_node(),
    LeafShortcut::annotation("a", "Add Count Type", AnnotationShortcut::AddCountType).into_node(),
    numbered("Select Count Type", |index| {
        ShortcutCommand::Annotation(AnnotationShortcut::SelectCountTypeAt(index))
    }),
];

const TRACE_SHORTCUTS: &[ShortcutNode] = &[
    LeafShortcut::annotation(
        "s",
        "Smart Trace",
        AnnotationShortcut::SetMode(ManualAnnotationTool::SmartTrace),
    )
    .into_node(),
    LeafShortcut::annotation("c", "Commit Path", AnnotationShortcut::CommitPath).into_node(),
    LeafShortcut::annotation(
        "z",
        "Delete Last Segment",
        AnnotationShortcut::DeleteLastDraftSegment,
    )
    .into_node(),
];

const VIEW_SHORTCUTS: &[ShortcutNode] = &[
    LeafShortcut::view("f", "Fit Image to View", ViewShortcut::ZoomFit).into_node(),
    LeafShortcut::view("=", "Zoom In", ViewShortcut::ZoomIn).into_node(),
    LeafShortcut::view("-", "Zoom Out", ViewShortcut::ZoomOut).into_node(),
    LeafShortcut::hyperstack(
        "]",
        "Next Channel",
        HyperstackShortcut::StepView {
            dimension: Dimension::C,
            direction: ListDirection::Down,
        },
    )
    .into_node(),
    LeafShortcut::hyperstack(
        "[",
        "Previous Channel",
        HyperstackShortcut::StepView {
            dimension: Dimension::C,
            direction: ListDirection::Up,
        },
    )
    .into_node(),
    LeafShortcut::view("b", "Toggle Sidebar", ViewShortcut::ToggleSidebar).into_node(),
    LeafShortcut::view(
        "p",
        "Show Pipeline",
        ViewShortcut::ShowTab(SidebarTab::Pipeline),
    )
    .into_node(),
    LeafShortcut::view(
        "a",
        "Show Annotations",
        ViewShortcut::ShowTab(SidebarTab::Annotations),
    )
    .into_node(),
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
    LeafShortcut::new("cmd-q", "Quit", ShortcutTarget::Quit)
        .with_context(None)
        .into_node(),
    LeafShortcut::new(
        "cmd-p",
        "Command Palette",
        ShortcutTarget::ToggleCommandPalette,
    )
    .hide_from_palette()
    .into_node(),
    LeafShortcut::view("cmd-o", "Load Images", ViewShortcut::OpenFile).into_node(),
    LeafShortcut::view("cmd-s", "Save Image", ViewShortcut::SaveImage).into_node(),
    LeafShortcut::annotation(
        "left",
        "Previous Count",
        AnnotationShortcut::NavigateCounts { forward: false },
    )
    .with_context(REVIEW_CONTEXT)
    .into_node(),
    LeafShortcut::annotation(
        "right",
        "Next Count",
        AnnotationShortcut::NavigateCounts { forward: true },
    )
    .with_context(REVIEW_CONTEXT)
    .into_node(),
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
fn format_key_sequence(keys: &str) -> String {
    keys.split_whitespace()
        .map(format_keystroke)
        .collect::<Vec<_>>()
        .join(" ")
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
    prefix_display: &str,
    index: &mut ShortcutIndex,
) {
    for node in nodes {
        match node {
            ShortcutNode::Leaf(leaf) => {
                let leaf_display = format_key_sequence(leaf.keys);
                let full_display: SharedString =
                    join_key_sequence(prefix_display, &leaf_display).into();
                let previous = index
                    .keys_by_target
                    .insert(leaf.target.clone(), full_display.clone());
                debug_assert!(
                    previous.is_none(),
                    "duplicate shortcut target: {:?}",
                    leaf.target
                );
                if leaf.in_palette {
                    index.palette_entries.push(PaletteShortcut {
                        label: leaf.label,
                        keys: full_display,
                        target: leaf.target.clone(),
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
                let group_display = format_key_sequence(keys);
                let next_prefix = [prefix_keys, &group_keys].concat();
                let next_display = join_key_sequence(prefix_display, &group_display);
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

/// Build the pending-overlay entries offered directly beneath a group, sorted by label.
fn build_next_keys(children: &[ShortcutNode]) -> Vec<NextKey> {
    let mut next: Vec<NextKey> = children
        .iter()
        .map(|child| match child {
            ShortcutNode::Leaf(leaf) => NextKey {
                key: format_key_sequence(leaf.keys).into(),
                label: SharedString::new_static(leaf.label),
            },
            ShortcutNode::Numbered { label, .. } => NextKey {
                key: format_digit_range(),
                label: SharedString::new_static(label),
            },
            ShortcutNode::Group { keys, label, .. } => NextKey {
                key: format_key_sequence(keys).into(),
                label: format!("{label}…").into(),
            },
        })
        .collect();
    next.sort_by(|a, b| {
        a.label
            .to_lowercase()
            .cmp(&b.label.to_lowercase())
            .then_with(|| a.label.cmp(&b.label))
    });
    next
}

/// Return the lazily initialized shortcut index.
fn get_shortcut_index() -> &'static ShortcutIndex {
    SHORTCUT_INDEX.get_or_init(|| {
        let mut index = ShortcutIndex {
            keys_by_target: HashMap::new(),
            palette_entries: Vec::new(),
            pending_groups: HashMap::new(),
        };
        collect_index_nodes(SHORTCUT_TREE, &[], "", &mut index);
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
            debug_assert!(false, "Invalid context for shortcut {keys:?}: {error}");
            eprintln!("Invalid context for shortcut {keys:?}: {error}");
            return;
        }
    };
    match KeyBinding::load(keys, action, predicate, false, None, &DummyKeyboardMapper) {
        Ok(binding) => {
            bindings.push(binding);
            sequences.push(split_key_sequence(keys));
        }
        Err(error) => {
            debug_assert!(false, "Invalid shortcut {keys:?}: {error}");
            eprintln!("Invalid shortcut {keys:?}: {error}");
        }
    }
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
            ShortcutNode::Leaf(leaf) => {
                let full_keys = join_key_sequence(prefix, leaf.keys);
                push_binding(
                    &full_keys,
                    leaf.target.to_action(),
                    leaf.context,
                    bindings,
                    sequences,
                );
            }
            ShortcutNode::Numbered { build, context, .. } => {
                for digit in SHORTCUT_DIGITS {
                    let full_keys = join_key_sequence(prefix, &digit.to_string());
                    let action = Box::new(AppShortcut::new(build(digit.saturating_sub(1))));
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

/// Append a shortcut's formatted keys to a button label, e.g. `"Open  ⌘O"`.
#[must_use]
pub fn format_label_with_shortcut(label: &str, target: impl Into<ShortcutTarget>) -> SharedString {
    get_shortcut_keys(target).map_or_else(
        || SharedString::from(label.to_owned()),
        |keys| format!("{label}  {keys}").into(),
    )
}

/// Append a shortcut's formatted keys in parentheses to a tooltip, e.g. `"Next count (→)"`.
#[must_use]
pub fn format_tooltip_with_shortcut(label: &str, target: impl Into<ShortcutTarget>) -> String {
    get_shortcut_keys(target).map_or_else(|| label.to_owned(), |keys| format!("{label} ({keys})"))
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
