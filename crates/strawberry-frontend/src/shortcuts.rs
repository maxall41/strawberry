use std::{ops::RangeInclusive, rc::Rc, slice};

use gpui::{
    Action, AnyElement, App, DummyKeyboardMapper, FontWeight, KeyBinding,
    KeyBindingContextPredicate, Keystroke, SharedString, div, prelude::*, px,
};

use crate::commands::{AnnotationSettings, ManagerSettings};
use crate::gui::{actions::actions, generic_picker::picker_surface, theme};

actions!([
    Quit,
    OpenFile,
    SaveImage,
    ToggleCommandPalette,
    PreviousCount,
    NextCount,
    SavePipeline,
    OpenPipeline,
    SelectNextTool,
    SelectPreviousTool,
    OpenAddToolMenu,
    RemoveSelectedTool,
    ToggleSelectedToolEnabled,
    SaveAnnotations,
    LoadAnnotations,
    SelectNextLayer,
    SelectPreviousLayer,
    ToggleLayerVisibility,
    RenameLayer,
    ConvertLayerToManual,
    NewCountLayer,
    NewTraceLayer,
    DeleteLayer,
    PlaceCountTool,
    DeleteCountTool,
    LassoCountTool,
    DeleteReviewedCount,
    AddCountType,
    SmartTraceTool,
    CommitPath,
    DeleteLastDraftSegment,
    ZoomIn,
    ZoomOut,
    ZoomFit,
    ToggleSidebar,
    NextChannel,
    PreviousChannel,
]);

/// Select the tool at a zero-based position in the pipeline.
#[derive(Clone, Debug, PartialEq, Eq, Action)]
#[action(no_json)]
pub struct SelectToolAt {
    pub index: usize,
}

/// Turn one input channel of the selected tool on or off.
#[derive(Clone, Debug, PartialEq, Eq, Action)]
#[action(no_json)]
pub struct ToggleToolInputChannel {
    pub channel: usize,
}

/// Turn one channel of the selected Compositor or Decomposer on or off.
#[derive(Clone, Debug, PartialEq, Eq, Action)]
#[action(no_json)]
pub struct ToggleCompositeChannel {
    pub channel: usize,
}

/// Select the count type at a zero-based position in the selected count layer.
#[derive(Clone, Debug, PartialEq, Eq, Action)]
#[action(no_json)]
pub struct SelectCountTypeAt {
    pub index: usize,
}

/// Leader-sequence bindings, unlike the system keys, stay out of the hyperstack importer so
/// its code editor keeps every keystroke.
const SHORTCUT_CONTEXT: Option<&str> = Some("!HyperstackImporter");
/// Bare arrow keys keep moving the cursor in text fields.
const REVIEW_CONTEXT: Option<&str> = Some("!TextInput && !HyperstackImporter");
/// The digits a numbered shortcut accepts after its keys.
const SHORTCUT_DIGITS: RangeInclusive<usize> = 1..=9;

pub enum ShortcutAction {
    Single(fn() -> Box<dyn Action>),
    /// Builds the action for the zero-based index of the digit typed after the keys.
    Numbered(fn(usize) -> Box<dyn Action>),
}

pub struct Shortcut {
    /// Space-separated keystrokes in GPUI's syntax, e.g. `"cmd-k p s"`.
    pub keys: &'static str,
    pub label: &'static str,
    pub action: ShortcutAction,
    pub in_palette: bool,
    context: Option<&'static str>,
}

/// A keystroke prefix that leads to several shortcuts, named in the pending-sequence overlay.
struct ShortcutGroup {
    keys: &'static str,
    label: &'static str,
}

/// Build a boxed unit action, so table entries can name an action type as a function pointer.
fn build_action<A: Action + Default>() -> Box<dyn Action> {
    Box::new(A::default())
}

/// Describe a shortcut that is bound in every context but the hyperstack importer.
const fn shortcut(
    keys: &'static str,
    label: &'static str,
    action: fn() -> Box<dyn Action>,
) -> Shortcut {
    Shortcut {
        keys,
        label,
        action: ShortcutAction::Single(action),
        in_palette: true,
        context: SHORTCUT_CONTEXT,
    }
}

/// Describe a shortcut followed by a digit from 1 to 9; the palette cannot offer it.
const fn numbered(
    keys: &'static str,
    label: &'static str,
    action: fn(usize) -> Box<dyn Action>,
) -> Shortcut {
    Shortcut {
        keys,
        label,
        action: ShortcutAction::Numbered(action),
        in_palette: false,
        context: SHORTCUT_CONTEXT,
    }
}

/// Every application shortcut. No sequence may be a prefix of another, so a typed prefix waits
/// for its next key instead of timing out.
pub const SHORTCUTS: &[Shortcut] = &[
    Shortcut {
        context: None,
        ..shortcut("cmd-q", "Quit", build_action::<Quit>)
    },
    Shortcut {
        context: None,
        in_palette: false,
        ..shortcut(
            "cmd-p",
            "Command Palette",
            build_action::<ToggleCommandPalette>,
        )
    },
    shortcut("cmd-o", "Load Images", build_action::<OpenFile>),
    shortcut("cmd-s", "Save Image", build_action::<SaveImage>),
    Shortcut {
        context: REVIEW_CONTEXT,
        ..shortcut("left", "Previous Count", build_action::<PreviousCount>)
    },
    Shortcut {
        context: REVIEW_CONTEXT,
        ..shortcut("right", "Next Count", build_action::<NextCount>)
    },
    shortcut("cmd-k p s", "Save Pipeline", build_action::<SavePipeline>),
    shortcut("cmd-k p o", "Open Pipeline", build_action::<OpenPipeline>),
    shortcut(
        "cmd-k p ]",
        "Select Next Tool",
        build_action::<SelectNextTool>,
    ),
    shortcut(
        "cmd-k p [",
        "Select Previous Tool",
        build_action::<SelectPreviousTool>,
    ),
    shortcut("cmd-k p a", "Add Tool", build_action::<OpenAddToolMenu>),
    shortcut(
        "cmd-k p d",
        "Remove Selected Tool",
        build_action::<RemoveSelectedTool>,
    ),
    numbered("cmd-k p", "Select Tool", |index| {
        Box::new(SelectToolAt { index })
    }),
    shortcut(
        "cmd-k p e",
        "Toggle Selected Tool",
        build_action::<ToggleSelectedToolEnabled>,
    ),
    numbered("cmd-k p c", "Toggle Tool Input Channel", |channel| {
        Box::new(ToggleToolInputChannel { channel })
    }),
    numbered("cmd-k p v", "Toggle Composite Channel", |channel| {
        Box::new(ToggleCompositeChannel { channel })
    }),
    shortcut(
        "cmd-k a s",
        "Save Annotations",
        build_action::<SaveAnnotations>,
    ),
    shortcut(
        "cmd-k a o",
        "Load Annotations",
        build_action::<LoadAnnotations>,
    ),
    shortcut(
        "cmd-k a ]",
        "Select Next Layer",
        build_action::<SelectNextLayer>,
    ),
    shortcut(
        "cmd-k a [",
        "Select Previous Layer",
        build_action::<SelectPreviousLayer>,
    ),
    shortcut(
        "cmd-k a v",
        "Toggle Layer Visibility",
        build_action::<ToggleLayerVisibility>,
    ),
    shortcut("cmd-k a r", "Rename Layer", build_action::<RenameLayer>),
    shortcut(
        "cmd-k a m",
        "Convert Layer to Manual",
        build_action::<ConvertLayerToManual>,
    ),
    shortcut(
        "cmd-k a c",
        "New Count Layer",
        build_action::<NewCountLayer>,
    ),
    shortcut(
        "cmd-k a t",
        "New Trace Layer",
        build_action::<NewTraceLayer>,
    ),
    shortcut("cmd-k a d", "Delete Layer", build_action::<DeleteLayer>),
    shortcut("cmd-k c p", "Place Counts", build_action::<PlaceCountTool>),
    shortcut(
        "cmd-k c d",
        "Delete Counts",
        build_action::<DeleteCountTool>,
    ),
    shortcut(
        "cmd-k c l",
        "Lasso Delete Counts",
        build_action::<LassoCountTool>,
    ),
    shortcut(
        "cmd-k c x",
        "Delete Reviewed Count",
        build_action::<DeleteReviewedCount>,
    ),
    shortcut("cmd-k c a", "Add Count Type", build_action::<AddCountType>),
    numbered("cmd-k c", "Select Count Type", |index| {
        Box::new(SelectCountTypeAt { index })
    }),
    shortcut("cmd-k t s", "Smart Trace", build_action::<SmartTraceTool>),
    shortcut("cmd-k t c", "Commit Path", build_action::<CommitPath>),
    shortcut(
        "cmd-k t z",
        "Delete Last Segment",
        build_action::<DeleteLastDraftSegment>,
    ),
    shortcut("cmd-k v f", "Fit Image to View", build_action::<ZoomFit>),
    shortcut("cmd-k v =", "Zoom In", build_action::<ZoomIn>),
    shortcut("cmd-k v -", "Zoom Out", build_action::<ZoomOut>),
    shortcut("cmd-k v ]", "Next Channel", build_action::<NextChannel>),
    shortcut(
        "cmd-k v [",
        "Previous Channel",
        build_action::<PreviousChannel>,
    ),
    shortcut("cmd-k v b", "Toggle Sidebar", build_action::<ToggleSidebar>),
    shortcut(
        "cmd-k v p",
        "Show Pipeline",
        build_action::<ManagerSettings>,
    ),
    shortcut(
        "cmd-k v a",
        "Show Annotations",
        build_action::<AnnotationSettings>,
    ),
];

const SHORTCUT_GROUPS: &[ShortcutGroup] = &[
    ShortcutGroup {
        keys: "cmd-k",
        label: "Shortcuts",
    },
    ShortcutGroup {
        keys: "cmd-k p",
        label: "Pipeline",
    },
    ShortcutGroup {
        keys: "cmd-k p c",
        label: "Tool Input Channels",
    },
    ShortcutGroup {
        keys: "cmd-k p v",
        label: "Composite Channels",
    },
    ShortcutGroup {
        keys: "cmd-k a",
        label: "Annotations",
    },
    ShortcutGroup {
        keys: "cmd-k c",
        label: "Counts",
    },
    ShortcutGroup {
        keys: "cmd-k t",
        label: "Traces",
    },
    ShortcutGroup {
        keys: "cmd-k v",
        label: "View",
    },
];

/// One key the pending-sequence overlay offers next, with what it does or the group it opens.
struct NextKey {
    key: SharedString,
    label: SharedString,
}

/// Expand a shortcut into its key sequences and actions, one per digit for a numbered shortcut.
fn expand_shortcut(shortcut: &Shortcut) -> Vec<(String, Box<dyn Action>)> {
    match shortcut.action {
        ShortcutAction::Single(build) => vec![(shortcut.keys.to_owned(), build())],
        ShortcutAction::Numbered(build) => SHORTCUT_DIGITS
            .map(|digit| {
                (
                    format!("{} {digit}", shortcut.keys),
                    build(digit.saturating_sub(1)),
                )
            })
            .collect(),
    }
}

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
pub fn format_key_sequence(keys: &str) -> SharedString {
    keys.split_whitespace()
        .map(format_keystroke)
        .collect::<Vec<_>>()
        .join(" ")
        .into()
}

/// Return the displayed key sequence bound to a single action, for tooltips.
pub fn get_shortcut_keys(action: &dyn Action) -> Option<SharedString> {
    SHORTCUTS.iter().find_map(|shortcut| match shortcut.action {
        ShortcutAction::Single(build) if build().partial_eq(action) => {
            Some(format_key_sequence(shortcut.keys))
        }
        _ => None,
    })
}

/// Bind every shortcut in the table, checking in debug builds that it stays prefix-free.
pub fn bind_shortcuts(cx: &mut App) {
    let mut sequences = Vec::new();
    let mut bindings = Vec::new();
    for shortcut in SHORTCUTS {
        let predicate = match shortcut
            .context
            .map(KeyBindingContextPredicate::parse)
            .transpose()
        {
            Ok(predicate) => predicate.map(Rc::new),
            Err(error) => {
                eprintln!("Invalid context for shortcut {:?}: {error}", shortcut.keys);
                continue;
            }
        };
        for (keys, action) in expand_shortcut(shortcut) {
            match KeyBinding::load(
                &keys,
                action,
                predicate.clone(),
                false,
                None,
                &DummyKeyboardMapper,
            ) {
                Ok(binding) => bindings.push(binding),
                Err(error) => eprintln!("Invalid shortcut {keys:?}: {error}"),
            }
            sequences.push(split_key_sequence(&keys));
        }
    }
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

/// Return the label of the group a typed prefix opens.
fn get_group_label(typed: &[String]) -> Option<&'static str> {
    SHORTCUT_GROUPS
        .iter()
        .find(|group| split_key_sequence(group.keys) == typed)
        .map(|group| group.label)
}

/// List the distinct keys that can follow the typed keystrokes, in table order.
fn get_next_keys(typed: &[String]) -> Vec<NextKey> {
    let mut next: Vec<NextKey> = Vec::new();
    for shortcut in SHORTCUTS {
        let keys = split_key_sequence(shortcut.keys);
        let Some(rest) = keys.strip_prefix(typed) else {
            continue;
        };
        let entry = match (rest, &shortcut.action) {
            ([], ShortcutAction::Numbered(_)) => NextKey {
                key: format!("{}–{}", SHORTCUT_DIGITS.start(), SHORTCUT_DIGITS.end()).into(),
                label: shortcut.label.into(),
            },
            ([key], ShortcutAction::Single(_)) => NextKey {
                key: format_keystroke(key).into(),
                label: shortcut.label.into(),
            },
            ([key, ..], _) => {
                let group = [typed, slice::from_ref(key)].concat();
                NextKey {
                    key: format_keystroke(key).into(),
                    label: format!("{}…", get_group_label(&group).unwrap_or_default()).into(),
                }
            }
            _ => continue,
        };
        if !next.iter().any(|existing| existing.key == entry.key) {
            next.push(entry);
        }
    }
    next
}

/// Build one overlay row: the key to press and what it does or which group it opens.
fn render_next_key(next: NextKey) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_2()
        .h(px(24.))
        .child(
            div()
                .flex_none()
                .min_w(px(36.))
                .px_1()
                .rounded_sm()
                .bg(theme::SURFACE_DEEP)
                .text_center()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .child(next.key),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_xs()
                .child(next.label),
        )
}

/// Build the overlay listing the keys that can continue a pending sequence, or `None` when no
/// sequence is pending.
pub fn render_pending_shortcuts(pending: &[Keystroke]) -> Option<AnyElement> {
    let typed: Vec<String> = pending.iter().map(Keystroke::unparse).collect();
    let next = get_next_keys(&typed);
    if next.is_empty() {
        return None;
    }
    let sequence = pending
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .pb_1()
        .mb_1()
        .border_b_1()
        .border_color(theme::BORDER_MUTED)
        .text_xs()
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .children(get_group_label(&typed)),
        )
        .child(div().text_color(theme::TEXT_MUTED).child(sequence));
    Some(
        div()
            .absolute()
            .bottom(px(16.))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                picker_surface()
                    .w(px(280.))
                    .p_2()
                    .child(header)
                    .children(next.into_iter().map(render_next_key)),
            )
            .into_any_element(),
    )
}
