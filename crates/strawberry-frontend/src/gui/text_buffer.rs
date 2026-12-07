use std::ops::Range;

use gpui::Keystroke;

/// Editable text with an insertion cursor, kept as a byte offset on a character boundary.
#[derive(Debug, Clone, Default)]
pub struct TextBuffer {
    text: String,
    cursor: usize,
}

impl TextBuffer {
    /// Create a buffer holding `text` with the cursor at its start.
    pub const fn new(text: String) -> Self {
        Self { text, cursor: 0 }
    }

    /// Return the buffer's text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Return the cursor's byte offset.
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// Return the byte offset of the character boundary before `offset`, or `offset` at the start.
    pub fn find_boundary_before(&self, offset: usize) -> usize {
        self.text
            .get(..offset)
            .unwrap_or_default()
            .chars()
            .next_back()
            .map_or(offset, |c| offset.saturating_sub(c.len_utf8()))
    }

    /// Return the byte offset of the character boundary after `offset`, or `offset` at the end.
    pub fn find_boundary_after(&self, offset: usize) -> usize {
        self.text
            .get(offset..)
            .unwrap_or_default()
            .chars()
            .next()
            .map_or(offset, |c| offset.saturating_add(c.len_utf8()))
    }

    /// Move the cursor to a byte offset, clamped to the text.
    pub fn move_cursor(&mut self, offset: usize) {
        self.cursor = offset.min(self.text.len());
    }

    /// Replace a byte range with `text` and place the cursor after the inserted text.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str) {
        let start = range.start.min(self.text.len());
        let end = range.end.clamp(start, self.text.len());
        self.text.replace_range(start..end, text);
        self.cursor = start.saturating_add(text.len());
    }

    /// Insert text at the cursor.
    pub fn insert(&mut self, text: &str) {
        self.replace_range(self.cursor..self.cursor, text);
    }

    /// Delete the text between the cursor and `offset`; return whether anything was deleted.
    pub fn delete_to(&mut self, offset: usize) -> bool {
        if offset == self.cursor {
            return false;
        }
        self.replace_range(self.cursor.min(offset)..self.cursor.max(offset), "");
        true
    }
}

/// Segments of an inline text field split around the cursor or whole-field selection.
pub struct InlineTextParts<'a> {
    pub before: &'a str,
    pub after: &'a str,
    pub all_selected: bool,
}

/// Result of dispatching one keystroke to an inline text field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineKeyOutcome {
    Handled,
    Submit,
    Cancel,
    Ignored,
}

/// Single-line inline text buffer supporting whole-field selection and cursor editing.
#[derive(Debug, Clone, Default)]
pub struct InlineTextBuffer {
    buffer: TextBuffer,
    select_all: bool,
}

impl InlineTextBuffer {
    /// Create an inline buffer holding `text` with all characters initially selected.
    pub fn new_selected(text: String) -> Self {
        let end = text.len();
        let mut buffer = TextBuffer::new(text);
        buffer.move_cursor(end);
        Self {
            buffer,
            select_all: true,
        }
    }

    /// Return the current text contents.
    pub fn get_text(&self) -> &str {
        self.buffer.text()
    }

    /// Split the text for rendering either a whole-field selection or a caret.
    pub fn split_for_display(&self) -> InlineTextParts<'_> {
        let text = self.buffer.text();
        if self.select_all {
            return InlineTextParts {
                before: text,
                after: "",
                all_selected: true,
            };
        }
        let cursor = self.buffer.cursor();
        InlineTextParts {
            before: text.get(..cursor).unwrap_or_default(),
            after: text.get(cursor..).unwrap_or_default(),
            all_selected: false,
        }
    }

    /// Insert `text`, replacing the entire value when all text is selected.
    pub fn insert_text(&mut self, text: &str) {
        if self.select_all {
            self.buffer = TextBuffer::default();
            self.select_all = false;
        }
        self.buffer.insert(text);
    }

    /// Apply a keystroke and report whether the field handled, submitted, cancelled, or ignored it.
    pub fn apply_keystroke(
        &mut self,
        stroke: &Keystroke,
        clipboard_text: Option<&str>,
    ) -> InlineKeyOutcome {
        match stroke.key.as_str() {
            "enter" => InlineKeyOutcome::Submit,
            "escape" => InlineKeyOutcome::Cancel,
            "a" if stroke.modifiers.platform
                && !stroke.modifiers.alt
                && !stroke.modifiers.control =>
            {
                self.select_all = true;
                InlineKeyOutcome::Handled
            }
            "v" if stroke.modifiers.platform
                && !stroke.modifiers.alt
                && !stroke.modifiers.control =>
            {
                if let Some(value) = clipboard_text {
                    let text = value.lines().next().unwrap_or_default();
                    self.insert_text(text);
                }
                InlineKeyOutcome::Handled
            }
            "backspace" | "delete" => {
                if self.select_all || stroke.modifiers.platform {
                    self.buffer = TextBuffer::default();
                } else {
                    let cursor = self.buffer.cursor();
                    let end = if stroke.key == "backspace" {
                        self.buffer.find_boundary_before(cursor)
                    } else {
                        self.buffer.find_boundary_after(cursor)
                    };
                    self.buffer.delete_to(end);
                }
                self.select_all = false;
                InlineKeyOutcome::Handled
            }
            "left" if !stroke.modifiers.platform && !stroke.modifiers.control => {
                let destination = if self.select_all {
                    0
                } else {
                    self.buffer.find_boundary_before(self.buffer.cursor())
                };
                self.buffer.move_cursor(destination);
                self.select_all = false;
                InlineKeyOutcome::Handled
            }
            "right" if !stroke.modifiers.platform && !stroke.modifiers.control => {
                let destination = if self.select_all {
                    self.buffer.text().len()
                } else {
                    self.buffer.find_boundary_after(self.buffer.cursor())
                };
                self.buffer.move_cursor(destination);
                self.select_all = false;
                InlineKeyOutcome::Handled
            }
            _ if !stroke.modifiers.platform && !stroke.modifiers.control => {
                let Some(text) = stroke
                    .key_char
                    .as_deref()
                    .filter(|text| !text.chars().any(char::is_control))
                else {
                    return InlineKeyOutcome::Ignored;
                };
                self.insert_text(text);
                InlineKeyOutcome::Handled
            }
            _ => InlineKeyOutcome::Ignored,
        }
    }
}
