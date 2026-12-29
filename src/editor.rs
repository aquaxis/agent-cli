//! Line editor with history navigation for the REPL prompt.
//!
//! Pure data model for in-terminal single-line editing with up/down arrow-key
//! history browsing. The terminal I/O (crossterm raw-mode, key events, line
//! redrawing) lives in `app/`; this module only manages the edit buffer and
//! history cursor.

/// Display width (number of terminal columns) of an arbitrary string. Full-width
/// CJK characters count as 2 columns; zero-width / combining marks as 0. Unknown
/// characters default to 1. This is the single source of column math shared by
/// the editor and the raw-mode renderer.
pub fn str_display_width(s: &str) -> usize {
    s.chars()
        .map(|c| unicode_width::UnicodeWidthChar::width(c).unwrap_or(1))
        .sum()
}

/// Character appended when a string had to be cut to fit one terminal row.
const ELLIPSIS: char = '…';

/// Flatten `s` onto a single line: newlines, tabs and other control characters
/// become spaces, runs of whitespace collapse to one, and the result is
/// trimmed. Used wherever arbitrary text (a prompt, tool arguments) has to be
/// shown on one terminal row without corrupting the display.
pub fn flatten_one_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for c in s.chars() {
        if c.is_whitespace() || c.is_control() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(c);
    }
    out
}

/// Cut `s` to at most `max_cols` display columns, marking a cut with a trailing
/// `…`. Measured in columns (not chars) so full-width CJK text is never cut
/// mid-cell, and the `…` itself is accounted for, so the result never exceeds
/// `max_cols`. Returns an empty string when there is no room at all.
pub fn truncate_display(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if str_display_width(s) <= max_cols {
        return s.to_string();
    }
    // Room for the content is one column less: the last cell carries the `…`.
    let budget = max_cols - 1;
    let mut out = String::new();
    let mut width = 0;
    for c in s.chars() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(1);
        if width + w > budget {
            break;
        }
        out.push(c);
        width += w;
    }
    out.push(ELLIPSIS);
    out
}

/// Break `s` into rows that each fit within `cols` display columns.
///
/// Existing newlines are hard breaks; anything longer than `cols` is wrapped
/// (greedily, by display column, so a full-width character is never split
/// across two rows) instead of being cut, so no text is lost. Tabs become
/// single spaces. Used to lay out a block of text — the live `thinking`
/// view — inside a fixed number of terminal rows.
pub fn wrap_display(s: &str, cols: usize) -> Vec<String> {
    if cols == 0 {
        return Vec::new();
    }
    let mut rows = Vec::new();
    for line in s.split('\n') {
        let line = line.trim_end_matches('\r');
        let mut current = String::new();
        let mut width = 0;
        for c in line.chars() {
            let c = if c == '\t' || c.is_control() { ' ' } else { c };
            let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(1);
            if width + w > cols {
                rows.push(std::mem::take(&mut current));
                width = 0;
            }
            current.push(c);
            width += w;
        }
        rows.push(current);
    }
    rows
}

/// State for the in-terminal line editor.
///
/// `history_index` is `None` when the user is editing a new line (not browsing
/// history). When navigating with ↑/↓, it points into the history vector.
/// `saved_draft` preserves the unfinished text the user was typing before they
/// pressed ↑, and is restored when they press ↓ past the newest entry.
#[derive(Debug, Default)]
pub struct InputState {
    /// Current line content being edited.
    pub line: String,
    /// Cursor position (byte offset) within `line`.
    pub cursor: usize,
    /// Index into the history vector when browsing; `None` when editing a new line.
    pub history_index: Option<usize>,
    /// The line content saved before the first ↑ press; restored on ↓-past-newest.
    pub saved_draft: Option<String>,
}

impl InputState {
    pub fn new() -> Self {
        Self {
            line: String::new(),
            cursor: 0,
            history_index: None,
            saved_draft: None,
        }
    }

    /// Insert a character at the cursor position.
    pub fn insert_char(&mut self, ch: char) {
        self.line.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    /// Delete the character before the cursor (Backspace).
    /// Returns `true` if a character was deleted.
    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        // Find the previous character boundary.
        let prev = self.line[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.line.drain(prev..self.cursor);
        self.cursor = prev;
        true
    }

    /// Delete the character at the cursor (Delete key).
    /// Returns `true` if a character was deleted.
    pub fn delete(&mut self) -> bool {
        if self.cursor >= self.line.len() {
            return false;
        }
        let next = self.line[self.cursor..]
            .char_indices()
            .nth(1)
            .map(|(i, _)| self.cursor + i)
            .unwrap_or(self.line.len());
        self.line.drain(self.cursor..next);
        true
    }

    /// Move cursor to the beginning of the line (Home / Ctrl+A).
    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    /// Move cursor to the end of the line (End / Ctrl+E).
    pub fn move_end(&mut self) {
        self.cursor = self.line.len();
    }

    /// Move cursor one character left. Returns `true` if the cursor moved.
    pub fn move_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let prev = self.line[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.cursor = prev;
        true
    }

    /// Move cursor one character right. Returns `true` if the cursor moved.
    pub fn move_right(&mut self) -> bool {
        if self.cursor >= self.line.len() {
            return false;
        }
        let next = self.line[self.cursor..]
            .char_indices()
            .nth(1)
            .map(|(i, _)| self.cursor + i)
            .unwrap_or(self.line.len());
        self.cursor = next;
        true
    }

    /// Compute the display width (number of terminal columns) of the text
    /// before the cursor position. This accounts for full-width CJK characters
    /// and other Unicode characters that occupy 2 columns on a terminal.
    pub fn display_cursor(&self) -> usize {
        str_display_width(&self.line[..self.cursor])
    }

    /// Navigate up (older) in the history. Saves the current line as a draft
    /// if this is the first ↑ press. Replaces the line with the history entry.
    pub fn navigate_up(&mut self, history: &[String]) {
        if history.is_empty() {
            return;
        }
        match self.history_index {
            None => {
                // First ↑ press: save current line as draft, go to newest entry.
                self.saved_draft = Some(std::mem::take(&mut self.line));
                self.history_index = Some(history.len() - 1);
            }
            Some(i) => {
                if i == 0 {
                    // Already at oldest; stay.
                    return;
                }
                self.history_index = Some(i - 1);
            }
        }
        self.line = history[self.history_index.unwrap()].clone();
        self.cursor = self.line.len();
    }

    /// Navigate down (newer) in the history. If past the newest entry,
    /// restore the saved draft.
    pub fn navigate_down(&mut self, history: &[String]) {
        match self.history_index {
            None => {
                // Already at bottom (new input); nothing to do.
                return;
            }
            Some(i) => {
                if i + 1 < history.len() {
                    self.history_index = Some(i + 1);
                    self.line = history[i + 1].clone();
                } else {
                    // Past newest: restore draft.
                    self.history_index = None;
                    self.line = self.saved_draft.take().unwrap_or_default();
                }
            }
        }
        self.cursor = self.line.len();
    }

    /// Exit history browsing mode, restoring the saved draft.
    /// If not browsing, this is a no-op.
    pub fn exit_history(&mut self) {
        if self.history_index.is_some() {
            self.history_index = None;
            self.line = self.saved_draft.take().unwrap_or_default();
            self.cursor = self.line.len();
        }
    }

    /// Clear the current line and reset history browsing state.
    pub fn clear_line(&mut self) {
        self.line.clear();
        self.cursor = 0;
        self.history_index = None;
        self.saved_draft = None;
    }

    /// Submit the current line: return the line content, clear the editor,
    /// and reset history browsing state.
    pub fn submit(&mut self) -> String {
        let line = std::mem::take(&mut self.line);
        self.cursor = 0;
        self.history_index = None;
        self.saved_draft = None;
        line
    }
}

#[cfg(test)]
#[path = "../tests/unit/editor.rs"]
mod tests;
