//! Session scrollback: the transcript of what the REPL has printed, the
//! arithmetic that decides which part of it a screen shows, and the wheel
//! position.
//!
//! agent-cli prints into the terminal's own scrollback and never redraws what
//! it has written, so scrolling the log while the prompt stays put needs the
//! application to keep its own copy of its output. Every REPL message already
//! passes through the four `raw_*` writers in `app/output.rs`; they tee into the
//! [`Transcript`] installed here, and nothing else in the tree has to know it
//! exists.
//!
//! Everything in this module except the process-wide handle is pure: the
//! wrapping, the viewport slice and the wheel position are functions of their
//! inputs, so the whole feature is unit-tested without a terminal.

use std::collections::VecDeque;
use std::sync::Mutex;

/// Rows one wheel notch moves the view — what terminals and pagers use.
pub const STEP: usize = 3;

/// Closing sequence written at the end of a wrapped row that still has a
/// colour open, so a style can never bleed into the row (or the prompt) below.
const RESET: &str = "\u{1b}[0m";

/// The lines the REPL has printed, oldest first, capped at `limit`.
///
/// A line is stored exactly as it went to the terminal — styling included — so
/// the scrolled view looks like what was on screen. Terminators are not
/// stored: the CR+LF rewriting the raw writers do happens after recording.
pub struct Transcript {
    lines: VecDeque<String>,
    limit: usize,
    /// The last line has no terminator yet, so the next chunk continues it.
    /// Streamed answer text arrives in fragments, and those fragments are one
    /// line on screen, not one line each.
    open: bool,
}

impl Transcript {
    pub fn new(limit: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            limit,
            open: false,
        }
    }

    /// Record a chunk exactly as it was written. Embedded newlines start new
    /// lines; a chunk that does not end in a newline leaves the last line open
    /// for the next one to continue.
    pub fn record(&mut self, chunk: &str) {
        if self.limit == 0 {
            return;
        }
        let ends_with_newline = chunk.ends_with('\n');
        let segments: Vec<&str> = chunk.split('\n').collect();
        // A trailing newline yields a final empty segment that is a
        // terminator, not a blank line.
        let count = if ends_with_newline {
            segments.len() - 1
        } else {
            segments.len()
        };
        for (i, seg) in segments.iter().take(count).enumerate() {
            if i == 0 && self.open {
                if let Some(last) = self.lines.back_mut() {
                    last.push_str(seg);
                    continue;
                }
            }
            self.push(seg.to_string());
        }
        self.open = !ends_with_newline;
    }

    /// Record one complete line — a prompt echo, the indicator's outcome row —
    /// closing whatever was open before it.
    pub fn record_line(&mut self, line: &str) {
        if self.limit == 0 {
            return;
        }
        self.record(line);
        self.open = false;
    }

    /// Record a complete message that is not part of the streamed text — a
    /// command's output, a notice. While a streamed line is still open the
    /// message goes in above it: it starts on a row of its own, and the
    /// stream's next chunk still continues the line it belongs to.
    pub fn record_message(&mut self, msg: &str) {
        if self.limit == 0 {
            return;
        }
        let streamed = if self.open {
            self.lines.pop_back()
        } else {
            None
        };
        self.open = false;
        self.record_line(msg);
        if let Some(line) = streamed {
            self.push(line);
            self.open = true;
        }
    }

    /// Close the line a stream left open, because nothing will continue it.
    pub fn close_line(&mut self) {
        self.open = false;
    }

    fn push(&mut self, line: String) {
        self.lines.push_back(line);
        while self.lines.len() > self.limit {
            self.lines.pop_front();
        }
    }

    pub fn lines(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.lines.iter().map(|s| s.as_str())
    }
}

/// An SGR sequence at the start of `s`: its byte length, and whether it resets.
/// Only sequences ending in `m` are colours; a cursor move or an erase is part
/// of the drawing and is left to be treated as text (the transcript never
/// contains one, since only finished messages are recorded).
pub(crate) fn sgr_at(s: &str) -> Option<(usize, bool)> {
    let body = s.strip_prefix("\u{1b}[")?;
    let end = body.find(|c: char| !c.is_ascii_digit() && c != ';')?;
    if body.as_bytes()[end] != b'm' {
        return None;
    }
    let params = &body[..end];
    // `\x1b[m` and `\x1b[0m` (or any all-zero parameter list) close a style.
    let is_reset = params.is_empty() || params.split(';').all(|p| p.chars().all(|c| c == '0'));
    Some(("\u{1b}[".len() + end + 1, is_reset))
}

/// Wrap a possibly styled line to `cols` printable columns.
///
/// SGR sequences cost no column and are never split: the style open at a break
/// is closed at the end of the row and re-opened at the start of the next, so
/// every row is self-closing and a colour cannot bleed into the prompt block.
/// Printable characters are measured exactly as [`crate::editor::wrap_display`]
/// measures them, so a full-width character never straddles two rows.
pub fn wrap_styled(line: &str, cols: usize) -> Vec<String> {
    if cols == 0 {
        return Vec::new();
    }
    let mut rows: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut width = 0usize;
    // The style sequence currently in effect, re-emitted after every break.
    let mut style = String::new();
    let mut i = 0;
    while i < line.len() {
        if let Some((len, is_reset)) = sgr_at(&line[i..]) {
            let seq = &line[i..i + len];
            if is_reset {
                style.clear();
            } else {
                style.push_str(seq);
            }
            current.push_str(seq);
            i += len;
            continue;
        }
        let raw = line[i..].chars().next().unwrap_or(' ');
        i += raw.len_utf8();
        let c = if raw == '\t' || raw.is_control() {
            ' '
        } else {
            raw
        };
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(1);
        if width + w > cols {
            rows.push(close_row(std::mem::take(&mut current), &style));
            current.push_str(&style);
            width = 0;
        }
        current.push(c);
        width += w;
    }
    rows.push(close_row(current, &style));
    rows
}

fn close_row(mut row: String, style: &str) -> String {
    if !style.is_empty() {
        row.push_str(RESET);
    }
    row
}

/// Total wrapped rows the transcript occupies at this width.
pub fn total_rows(t: &Transcript, cols: usize) -> usize {
    t.lines().map(|l| wrap_styled(l, cols).len()).sum()
}

/// The furthest the view can travel from the bottom: everything that does not
/// fit on a screen of `rows` rows.
pub fn max_offset(t: &Transcript, cols: usize, rows: usize) -> usize {
    total_rows(t, cols).saturating_sub(rows)
}

/// One drawn row, and whether it is the continuation of the row above it.
///
/// The screen shows wrapped rows; a selection copied off it has to put the
/// wrapping back the way it found it, so a row remembers whether the line it
/// belongs to started here or further up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub text: String,
    /// `true` when this row is the tail of a line that began on an earlier row.
    pub continues: bool,
}

/// The last `want` wrapped rows of the transcript, in order. Walks backwards
/// and stops as soon as it has enough, so a screenful costs a screenful of
/// wrapping however long the session has been.
fn tail_rows(t: &Transcript, cols: usize, want: usize) -> Vec<Row> {
    if want == 0 || cols == 0 {
        return Vec::new();
    }
    let mut out: Vec<Row> = Vec::with_capacity(want);
    for line in t.lines().rev() {
        let rows = wrap_styled(line, cols);
        // Walking backwards, every row but the first of a line continues it.
        for (i, row) in rows.into_iter().enumerate().rev() {
            out.push(Row {
                text: row,
                continues: i > 0,
            });
            if out.len() >= want {
                out.reverse();
                return out;
            }
        }
    }
    out.reverse();
    out
}

/// The transcript rows a screen of `rows` rows shows at `offset` — the slice
/// ending `offset` wrapped rows above the end of the transcript, each row
/// carrying whether it continues the line above it. Fewer rows are returned
/// when the transcript is shorter than the screen.
pub fn marked_rows(t: &Transcript, cols: usize, rows: usize, offset: usize) -> Vec<Row> {
    if rows == 0 {
        return Vec::new();
    }
    let mut tail = tail_rows(t, cols, rows + offset);
    // Drop the `offset` rows below the view, then keep the last `rows` of what
    // is left.
    let keep = tail.len().saturating_sub(offset);
    tail.truncate(keep);
    if tail.len() > rows {
        tail.drain(..tail.len() - rows);
    }
    tail
}

/// Transcript rows a screen of `height` rows has left once a prompt block of
/// `prompt_rows` rows is pinned to its bottom. Saturates on a terminal too
/// short to hold both, where the prompt alone is drawn.
pub fn body_rows(height: usize, prompt_rows: u16) -> usize {
    height.saturating_sub(prompt_rows as usize)
}

/// The transcript's last `want` wrapped rows as plain row strings — the turn
/// zone's region replay's transport (the log the scrollable region replays).
/// The rows keep the styling they were recorded with, each self-closing. An
/// installed transcript with less than `want` wrapped rows returns what is
/// there; `None` when no transcript is installed (piped/serve paths).
pub fn tail_for_region(cols: usize, want: usize) -> Option<Vec<String>> {
    with(|t| {
        tail_rows(t, cols, want)
            .into_iter()
            .map(|r| r.text)
            .collect()
    })
}

/// Where the view sits, in wrapped rows above the bottom of the transcript.
/// `0` is the live view — the bottom — and is the only position in which no
/// overlay is drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScrollView {
    offset: usize,
}

impl ScrollView {
    pub fn offset(&self) -> usize {
        self.offset
    }

    pub fn is_active(&self) -> bool {
        self.offset > 0
    }

    /// Move by `delta` rows — positive towards the start of the transcript —
    /// clamped to `0..=max_offset`. Returns whether the position changed, so a
    /// burst of wheel reports costs one repaint rather than one each.
    pub fn scroll(&mut self, delta: isize, max_offset: usize) -> bool {
        let target = if delta >= 0 {
            self.offset.saturating_add(delta as usize)
        } else {
            self.offset.saturating_sub(delta.unsigned_abs())
        }
        .min(max_offset);
        let changed = target != self.offset;
        self.offset = target;
        changed
    }

    /// Back to the live view.
    pub fn reset(&mut self) {
        self.offset = 0;
    }
}

/// The transcript for this process, installed by the interactive REPL when the
/// scrollback is enabled. The `raw_*` writers are free functions called from
/// the display task, the input loop and the command handlers, so the buffer is
/// reached through a handle rather than threaded through every caller. The
/// piped loop and `run_headless` never install one and pay nothing for it.
static TRANSCRIPT: Mutex<Option<Transcript>> = Mutex::new(None);

fn with_lock<R>(f: impl FnOnce(&mut Option<Transcript>) -> R) -> R {
    let mut guard = TRANSCRIPT.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
}

/// Under test, the thread that installed the current transcript.
///
/// In a real session one transcript is installed for the life of the process
/// and several tasks write into it, so there is nothing to gate. Under test the
/// transcript is process-wide while the tests are not: the `raw_*` writers tee
/// every REPL message into it, so **any** test that exercises a printing path
/// appends to whatever transcript another test happens to have installed. The
/// tests that own one take `tests::test_lock`, but the ones writing indirectly have
/// no idea they are writing at all and cannot reasonably be asked to.
///
/// Gating on the installing thread closes that gap at the source rather than
/// chasing every caller. That is why this gate stands here and not with the
/// tests: only the functions that install and record can hold it.
#[cfg(test)]
static OWNER: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);

/// Whether the calling thread may write to the installed transcript.
#[cfg(test)]
fn may_record() -> bool {
    let owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
    match *owner {
        Some(id) => id == std::thread::current().id(),
        None => true,
    }
}

#[cfg(not(test))]
fn may_record() -> bool {
    true
}

/// Start recording, keeping at most `limit` lines. A `limit` of 0 records
/// nothing, which is how `[ui] scrollback_lines = 0` disables the feature.
pub fn install(limit: usize) {
    #[cfg(test)]
    {
        let mut owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
        *owner = Some(std::thread::current().id());
    }
    with_lock(|slot| *slot = Some(Transcript::new(limit)));
}

/// Record a chunk if a transcript is installed; a no-op otherwise.
pub fn record(chunk: &str) {
    if !may_record() {
        return;
    }
    with_lock(|slot| {
        if let Some(t) = slot.as_mut() {
            t.record(chunk);
        }
    });
}

/// Record one complete line if a transcript is installed.
pub fn record_line(line: &str) {
    if !may_record() {
        return;
    }
    with_lock(|slot| {
        if let Some(t) = slot.as_mut() {
            t.record_line(line);
        }
    });
}

/// Record a message that is not part of the streamed text, if a transcript is
/// installed (see [`Transcript::record_message`]).
pub fn record_message(msg: &str) {
    if !may_record() {
        return;
    }
    with_lock(|slot| {
        if let Some(t) = slot.as_mut() {
            t.record_message(msg);
        }
    });
}

/// Close the line a stream left open, if a transcript is installed.
pub fn close_line() {
    if !may_record() {
        return;
    }
    with_lock(|slot| {
        if let Some(t) = slot.as_mut() {
            t.close_line();
        }
    });
}

/// Read the transcript, if there is one.
pub fn with<R>(f: impl FnOnce(&Transcript) -> R) -> Option<R> {
    with_lock(|slot| slot.as_ref().map(f))
}

#[cfg(test)]
#[path = "../tests/unit/scroll.rs"]
pub(crate) mod tests;
