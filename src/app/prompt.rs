use super::*;

/// The parameters of [`render_prompt_with_run`]: the prompt identity
/// (`theme`, `role`, `prompt`, `input`), the subagent rows as the caller
/// composed them (`peer_lines`), plus the optional running turn's elapsed row
/// (`run_row`), which only the scrolled mid-turn face carries.
pub(super) struct PromptRunParams<'a> {
    pub(super) theme: &'a Theme,
    pub(super) role: Role,
    pub(super) prompt: &'a str,
    pub(super) input: &'a InputState,
    pub(super) peer_lines: Vec<String>,
    pub(super) run_row: Option<String>,
}

/// The parameters of [`PromptRenderer::render`], bundled so the method's
/// signature stays under the argument-count lint (the 0.53.2 convention:
/// long parameter lists became small structs). `theme` colours the drawn
/// block; `input` is the editing buffer the line is drawn from; the rest
/// name the optional rows painted above it.
pub(super) struct RenderParams<'a> {
    pub(super) theme: &'a Theme,
    pub(super) role: Role,
    pub(super) prompt: &'a str,
    pub(super) input: &'a InputState,
    pub(super) suggestion: Option<&'a str>,
    pub(super) peer_lines: &'a [String],
    pub(super) run_row: Option<&'a str>,
    pub(super) marker: Option<&'a str>,
}

/// The line that asks for the approval of a tool call. It is shown in full,
/// and nothing in it can move the cursor, hide or reorder what the user is
/// asked about: the tool's name and its arguments come from the model.
pub(super) fn approval_text(request: &ApprovalRequest) -> String {
    let asker = match &request.asker {
        Some(name) => format!("{name} "),
        None => String::new(),
    };
    visible(&format!(
        "[tool approval] {asker}{} {}",
        request.tool_name, request.args
    ))
}

/// The row below a request that is taller than the screen: what it asks, and for
/// whom, has scrolled out of sight.
pub(super) fn long_request_line(
    request: &ApprovalRequest,
    width: usize,
    height: usize,
) -> Option<String> {
    let rows = usize::from(printed_rows(&approval_text(request), width)?);
    let asker = request.asker.as_deref()?;
    // It shares the screen with this row and the question.
    (rows + 2 > height)
        .then(|| format!("[request of {asker}: {rows} rows; scroll up to read all of it]"))
}

/// `text` with every character that acts on the display, or that shows nothing,
/// written as `\u{…}`.
pub(super) fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_deceptive(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

fn is_deceptive(c: char) -> bool {
    c.is_control() // C0, DEL and C1
        || matches!(c,
            // Line and paragraph separators.
            '\u{2028}' | '\u{2029}'
            // Bidirectional marks, embeddings, overrides and isolates.
            | '\u{061C}' | '\u{200E}' | '\u{200F}'
            | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            // Characters without a shape of their own.
            | '\u{00AD}' | '\u{034F}' | '\u{115F}' | '\u{1160}'
            | '\u{17B4}' | '\u{17B5}' | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200D}' | '\u{2060}'..='\u{2065}'
            | '\u{206A}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF0}'..='\u{FFFB}'
            | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E0FFF}')
}

/// Compute the rendered layout of a prompt + edit buffer for a terminal of the
/// given width. Returns `(end_row, cursor_row, cursor_col)`, all measured in
/// terminal cells relative to the top-left of the rendered block:
///
/// - `end_row`: the physical row the cursor sits on after the whole content is
///   printed (accounting for the "phantom" last-column wrap, where a line that
///   exactly fills the width leaves the cursor on the same row rather than the
///   next one).
/// - `cursor_row` / `cursor_col`: where the logical cursor should be placed.
///
/// `prompt_cols` is the display width of the prompt prefix, `cursor_cols` the
/// display width of the text before the cursor, and `total_cols` the display
/// width of the prompt + entire line. `width` is the terminal width in columns
/// (clamped to at least 1 by the caller).
pub(super) fn layout_cursor(
    prompt_cols: usize,
    cursor_cols: usize,
    total_cols: usize,
    width: usize,
) -> (usize, usize, usize) {
    let w = width.max(1);
    let cursor_abs = prompt_cols + cursor_cols;
    // Physical row of the cursor after printing all content. When the content
    // fills the final row exactly, the terminal keeps the cursor on that row
    // (pending-wrap) instead of advancing, so subtract one in that case.
    let end_row = if total_cols == 0 {
        0
    } else if total_cols.is_multiple_of(w) {
        total_cols / w - 1
    } else {
        total_cols / w
    };
    let cursor_row = cursor_abs / w;
    let cursor_col = cursor_abs % w;
    (end_row, cursor_row, cursor_col)
}

/// Stateful, wrap-aware renderer for the raw-mode prompt line.
///
/// In raw mode the terminal performs no cursor or wrap bookkeeping for us, so the
/// renderer tracks how many physical rows down from the top of the rendered block
/// the cursor currently sits (`cursor_row`). On each render it moves back up to the
/// top of the previous block, clears it (including any wrapped rows), reprints the
/// prompt + line, and positions the cursor at the correct (row, column) computed
/// from display widths — fixing both multibyte cursor drift and line wrapping.
pub(super) struct PromptRenderer {
    /// Physical row offset of the cursor from the top of the last rendered block.
    pub(super) cursor_row: u16,
    /// Rows the subagent status block occupies above the rendered block (or
    /// above the suggestion row when one is shown). They are part of the
    /// tracked region, so `clear_block` erases them together with the block
    /// and a finished subagent's row vanishes at the next render rather than
    /// leaving a stale line on the live screen.
    pub(super) peer_rows: u16,
    /// Transient rows the last render placed above the prompt span but below
    /// the peer rows: the running turn's elapsed row, the scroll marker and
    /// the candidate hint. Unlike `peer_rows` and `cursor_row` this counter
    /// never drives the erase; it feeds the shrink anchor below.
    pub(super) hint_rows: u16,
    /// Blank rows the renderer owns between the log tail and the prompt block.
    /// A block that shrinks (the candidate hint's row disappearing) keeps the
    /// freed row instead of painting one row higher — the prompt line never
    /// moves up — and records the blank here; a block that grows back reuses
    /// these rows before sinking lower. `clear_block` erases them too whenever
    /// the caller surrenders the region, so nothing stray survives a notice
    /// print or a submit.
    pub(super) spare_rows: u16,
    /// The peers' band face (as plain composed text, [`Role::Peer`] styling
    /// applied at paint time) the last render of this renderer actually placed
    /// on the screen. The input loop's at-rest band beat compares its fresh
    /// composition against this — the truth on screen — so a beat that changes
    /// nothing repaints nothing. Kept here beside the bookkeeping that decides
    /// the erase: [`Self::render`] re-records it on every paint of these rows
    /// and every wipe of the region (`reset`/`clear_block`) empties it, so the
    /// next beat's comparison starts from what is really drawn now. Cache-only:
    /// never written to the record.
    pub(super) peer_face: Vec<String>,
    /// The registry reading the band is composed from between two readings.
    /// No wipe of the region touches it: it says nothing about the screen.
    pub(super) peer_reading: PeerReading,
}

impl PromptRenderer {
    pub(super) fn new() -> Self {
        Self {
            cursor_row: 0,
            peer_rows: 0,
            hint_rows: 0,
            spare_rows: 0,
            peer_face: Vec::new(),
            peer_reading: PeerReading::default(),
        }
    }

    /// Mark the cursor as being on a fresh, empty line (no previous block above).
    /// Call this after emitting a newline outside the renderer (e.g. after submit
    /// or printing an out-of-band message).
    pub(super) fn reset(&mut self) {
        self.cursor_row = 0;
        self.peer_rows = 0;
        self.hint_rows = 0;
        self.spare_rows = 0;
        self.peer_face.clear();
    }

    /// Surrender the tracked region for an out-of-band print at rest (a
    /// notice, an ask's outcome, a `[clip]` line) and remember where the
    /// prompt stood. `clear_block(false)` climbs over the owned blank rows,
    /// the band and the rows above the prompt span, so the next print lands
    /// right below the log; the returned [`Hold`] carries how many rows that
    /// freed above the prompt row, and [`Self::reset_holding`] turns what the
    /// print did not refill into an anchor for the next render. Armed, the
    /// zone owns the screen: nothing was freed.
    pub(super) fn surrender(&mut self, stdout: &mut std::io::Stdout) -> Hold {
        let freed = if zone_armed() {
            0
        } else {
            surrender_freed(self.peer_rows, self.hint_rows, self.spare_rows)
        };
        self.clear_block(stdout, false);
        Hold {
            freed,
            mark: seam_rows(),
        }
    }

    /// `reset` after a surrendering print, keeping the prompt on its row:
    /// the rows `hold` freed that the print (counted by the raw print seam
    /// since the surrender) did not refill are seeded as the anchor's "old
    /// above" (`hint_rows`, which feeds `render`'s shrink anchor but never
    /// the erase — `clear_climb` reads `peer_rows + cursor_row`, both zero
    /// here). The next render then moves down by what remains beyond its own
    /// band and records it as spare, exactly as a shrink at rest does; a
    /// band at least that tall grows downward as before. Armed, plain reset.
    pub(super) fn reset_holding(&mut self, hold: Hold) {
        self.reset();
        if !zone_armed() {
            self.hint_rows = anchor_hold(hold.freed, seam_rows().wrapping_sub(hold.mark));
        }
    }

    pub(super) fn terminal_width() -> usize {
        terminal::size()
            .map(|(w, _)| w as usize)
            .unwrap_or(80)
            .max(1)
    }

    /// Move to the top-left of the previously rendered block and clear it
    /// (including any wrapped rows below). Leaves the cursor at column 0 and
    /// resets the tracked row to 0.
    ///
    /// `keep_spare` decides what happens to the owned blank rows between the
    /// log tail and the block: the render path keeps them (the hint's slot
    /// survives the erase and the prompt line holds its row), while callers
    /// that surrender the region — a notice print, a submit echo, the
    /// shutdown — absorb them, so the next print lands directly below the log.
    pub(super) fn clear_block(&mut self, stdout: &mut impl Write, keep_spare: bool) {
        use crossterm::cursor::{MoveToColumn, MoveUp};
        // The armed zone: the beat owns the rows above the span and the
        // shared cursor is parked on the pinned prompt's caret — the
        // relative repair (MoveUp + clear downward) would cut into the wrong
        // rows. The flags reset quietly and the screen is left to the zone;
        // the next armed render repaints the span in place.
        if zone_armed() {
            self.cursor_row = 0;
            self.peer_rows = 0;
            self.hint_rows = 0;
            self.spare_rows = 0;
            self.peer_face.clear();
            return;
        }
        // The whole tracked region — plus the owned blank rows above it when
        // the caller surrenders them — climbed from the cursor. The erase
        // (`Clear(FromCursorDown)` from the region top) covers the rest.
        let rows = clear_climb(keep_spare, self.peer_rows, self.cursor_row, self.spare_rows);
        if rows > 0 {
            let _ = stdout.execute(MoveUp(rows));
        }
        let _ = stdout.execute(MoveToColumn(0));
        let _ = stdout.execute(terminal::Clear(ClearType::FromCursorDown));
        self.cursor_row = 0;
        self.peer_rows = 0;
        self.hint_rows = 0;
        // The render path keeps the owned blank rows (they still stand above
        // the cursor, which sits on the old region's top row), so the anchor
        // that follows can reuse them; a surrender climbed them and absorbs
        // them here.
        self.spare_rows = spare_after_clear(keep_spare, self.spare_rows);
        self.peer_face.clear();
        let _ = stdout.flush();
    }

    /// Finalize a submitted line: clear the in-progress (cursor-positioned)
    /// render, then re-emit `prompt` + the submitted `line` as a static, fully
    /// visible line followed by a newline — like a normal shell echoing input on
    /// Enter. Leaves the cursor at column 0 of a fresh line. Returns the
    /// surrender's [`Hold`] net of the echo's rows: a caller that repaints the
    /// prompt with no turn starting (a slash command, a blank line) hands it
    /// to [`Self::reset_holding`] so the prompt keeps its row; a caller that
    /// starts a turn drops it.
    pub(super) fn finish_line(
        &mut self,
        stdout: &mut std::io::Stdout,
        theme: &Theme,
        prompt_role: Role,
        prompt: &str,
        line: &str,
    ) -> Hold {
        use crossterm::style::Print;
        // The armed zone: the echo belongs to the record and the beat
        // surfaces it — writing here would cut into or scroll the standing
        // shape the zone owns.
        if zone_armed() {
            self.clear_block(stdout, false);
            let styled_prompt = theme.out(prompt_role, prompt);
            let styled_line = theme.out(Role::InputText, line);
            crate::scroll::record_message(&format!("{styled_prompt}{styled_line}"));
            return Hold::NONE;
        }
        // Remove the interactive render (cursor may be mid-line) before echoing.
        // The region is surrendered here: the spare rows are absorbed, so the
        // echo lands directly below the log.
        let mut hold = self.surrender(stdout);
        let styled_prompt = theme.out(prompt_role, prompt);
        let styled_line = theme.out(Role::InputText, line);
        // The echo is what stays on screen — the block being edited is not.
        crate::scroll::record_message(&format!("{styled_prompt}{styled_line}"));
        let _ = stdout.execute(Print(&styled_prompt));
        let _ = stdout.execute(Print(&styled_line));
        // Advance to a fresh line; CR+LF is required in raw mode.
        let _ = stdout.execute(Print("\r\n"));
        self.cursor_row = 0;
        let _ = stdout.flush();
        // The echo bypasses the seam, so its rows come off the hold here; an
        // echo whose rows cannot be measured (a control character) holds
        // nothing.
        hold.freed = match printed_rows(&format!("{prompt}{line}"), Self::terminal_width()) {
            Some(rows) => anchor_hold(hold.freed, u64::from(rows)),
            None => 0,
        };
        hold
    }

    /// Render `prompt` + the editor buffer, wrapping correctly and positioning the
    /// cursor at the logical insertion point. When `suggestion` is `Some`, a
    /// one-line candidate hint is printed **above** the prompt line (used for live
    /// slash-command completion), so the line being typed always stays at the
    /// bottom of the block where the eye already is. The hint occupies one extra
    /// row at the top of the block, which `clear_block` removes on the next render
    /// (it moves to the block top and clears downward). The subagent status rows
    /// (`peer_lines`) print above the whole tracked region and are erased with it.
    /// When `run_row` is `Some`, the running turn's elapsed row is printed above
    /// the block's rows — display-only, never recorded — and when `marker` is
    /// `Some`, the scroll state row (`Message below`) is printed on the row
    /// immediately above the block's first row. Both are part of the tracked
    /// region, so the fold below counts them and the next render's erase reaches
    /// past them.
    ///
    /// The repaint reaches the terminal as one frame: the erase never shows.
    pub(super) fn render(&mut self, stdout: &mut std::io::Stdout, p: RenderParams) {
        let mut frame = Vec::new();
        self.compose(&mut frame, p);
        put_frame(stdout, &frame);
    }

    /// [`Self::render`] into `frame`, for the caller to send.
    pub(super) fn compose(&mut self, frame: &mut Vec<u8>, p: RenderParams) {
        use crossterm::cursor::{MoveDown, MoveToColumn, MoveUp};
        use crossterm::style::Print;

        let RenderParams {
            theme,
            role: prompt_role,
            prompt,
            input: state,
            suggestion,
            peer_lines,
            run_row,
            marker,
        } = p;
        let width = Self::terminal_width();

        // Measure the coming block before touching the screen: the render is
        // bottom-anchored against shrinkage, so the rows the block will place
        // above the prompt span must be known before the previous block is
        // erased. Pure arithmetic — no terminal queries beyond the width —
        // so the measurement cannot observe or disturb what follows.
        let above_rows = u16::from(run_row.is_some()) + u16::from(marker.is_some());
        let sug_rows = suggestion_rows(suggestion, width);
        let new_above = peer_lines.len() as u16 + above_rows + sug_rows;

        // 1. Clear the previous block (handles multi-row renders + suggestion).
        // The erase covers the tracked region only — the spare rows above it
        // survive this step, because a growing block reuses them instead of
        // painting over the log.
        let old_above = self.peer_rows + self.hint_rows;
        self.clear_block(frame, true);
        // Anchor against the block's shrinkage: the rows above the span
        // (peers, elapsed row, marker, hint) decide where the span's bottom
        // row lands. Fewer rows than the last render painted means the block
        // would sit one row higher — the prompt line would climb — so the
        // paint starts lower instead: the span keeps its row and the freed
        // rows become the renderer's own blank rows (`spare_rows`). More rows
        // means the block grows downward; it reuses the spare rows first,
        // before sinking into fresh space below the block. Pure arithmetic,
        // decided by the helper below so the pins can bind it without a
        // terminal.
        let (move_down, move_up) = hint_anchor(old_above, new_above, self.spare_rows);
        if move_down > 0 {
            let _ = frame.execute(MoveDown(move_down));
        }
        if move_up > 0 {
            let _ = frame.execute(MoveUp(move_up));
        }
        self.spare_rows = spare_after_anchor(old_above, new_above, self.spare_rows);
        self.hint_rows = above_rows + sug_rows;

        // 2. Print the subagent status rows above the block's rows, oldest
        //    first (the painter works downward), so the newest stands on the
        //    row nearest the block — the instruction's bottom-up ordering. The
        //    block owns the screen's bottom rows, so these stack from the row
        //    above it.
        for line in peer_lines {
            let _ = frame.execute(Print(theme.err(Role::Peer, line)));
            // CR+LF is required in raw mode; this lands at column 0 of the
            // next row, where the following peer line or the block begins.
            let _ = frame.execute(Print("\r\n"));
        }
        self.peer_rows = peer_lines.len() as u16;
        // The beat's cache: what this paint actually shows, the input loop's
        // at-rest band beat compares against it.
        self.peer_face = peer_lines.to_vec();

        // 2.5 The running turn's elapsed row: display-only, printed
        //     above the block's rows — the row the live screen stands directly
        //     above the prompt span, so the scrolled screen keeps it in sight
        //     while a selection is made. It is never recorded here: only
        //     `finish_line` writes the transcript.
        let mut above_rows = 0u16;
        if let Some(run_row) = run_row {
            let _ = frame.execute(Print(theme.err(Role::Progress, run_row)));
            let _ = frame.execute(Print("\r\n"));
            above_rows += 1;
        }

        // 2.6 The scroll marker: the row immediately above the block's
        //     first row, so the prompt the eye is on stays the last thing on
        //     the screen and the marker names what the view has left below.
        //     It is part of the tracked region now, so the fold at the end
        //     counts it and the next render's erase climbs past it.
        if let Some(marker) = marker {
            let _ = frame.execute(Print(theme.out(
                Role::Scrolled,
                &crate::editor::truncate_display(marker, width.saturating_sub(1)),
            )));
            let _ = frame.execute(Print("\r\n"));
            above_rows += 1;
        }

        // 3. Print the candidate hint first, on its own row above the prompt block.
        //    Skipped when the terminal is too narrow to be useful (e.g. a pty
        //    with no reported size), so we never render a lone ellipsis.
        let sug_rows = suggestion_rows(suggestion, width);
        if sug_rows > 0 {
            let sug = truncate_suggestion(suggestion.unwrap_or(""), width - 1);
            let _ = frame.execute(Print(theme.out(Role::Hint, &sug)));
            // CR+LF is required in raw mode; this lands at column 0 of the
            // prompt row, one row below the hint.
            let _ = frame.execute(Print("\r\n"));
        }

        // 4. Print prompt + line; the terminal auto-wraps long content.
        let _ = frame.execute(Print(theme.out(prompt_role, prompt)));
        let _ = frame.execute(Print(theme.out(Role::InputText, &state.line)));

        // 5. Compute the target cursor position within the prompt rows. The
        //    measurements are taken from the *plain* text: a style adds no
        //    printable column, but its escape sequence would be counted.
        let prompt_cols = crate::editor::str_display_width(prompt);
        let total_cols = prompt_cols + state.display_width();
        let cursor_cols = state.display_cursor();
        let (end_row, cursor_row, cursor_col) =
            layout_cursor(prompt_cols, cursor_cols, total_cols, width);

        // 6. Move from the post-print position (end_row) to the cursor row.
        //    Both are relative to the prompt row, so the hint above does not
        //    change this step — only the block-relative bookkeeping in 7.
        if end_row > cursor_row {
            let _ = frame.execute(MoveUp((end_row - cursor_row) as u16));
        } else if cursor_row > end_row {
            // Cursor belongs on a fresh wrapped row past the printed content
            // (cursor at the end of a line that exactly fills the width).
            let _ = frame.execute(MoveDown((cursor_row - end_row) as u16));
        }
        let _ = frame.execute(MoveToColumn(cursor_col as u16));

        // 6. Remember where the cursor ended up for the next render, counting
        //    the hint row so `clear_block` moves all the way back to the top
        //    of the tracked region (the peer rows included), plus the rows
        //    printed above the block — the running turn's elapsed row and the
        //    scroll marker — so the next erase climbs past them and neither
        //    leaves a stale row behind.
        self.cursor_row = above_rows + sug_rows + cursor_row as u16;
    }
}

/// Send one composed repaint to the terminal as a unit, so that no half of it
/// is ever shown: in a single write, and marked as a synchronized update for
/// the frames a terminal needs more than one read for. Terminals that do not
/// know the marks ignore them.
///
/// `Stdout` is line-buffered and would send the text up to the last newline
/// and the rest apart, so its descriptor is written to directly.
pub(super) fn put_frame(stdout: &mut std::io::Stdout, frame: &[u8]) {
    use std::os::fd::AsFd;
    let unit = synchronized(frame);
    let mut out = stdout.lock();
    let _ = out.flush();
    let _ = match out.as_fd().try_clone_to_owned() {
        Ok(fd) => std::fs::File::from(fd).write_all(&unit),
        Err(_) => out.write_all(&unit).and_then(|()| out.flush()),
    };
}

/// `frame` between the marks of a synchronized update.
fn synchronized(frame: &[u8]) -> Vec<u8> {
    let mut unit = Vec::with_capacity(frame.len() + 16);
    let _ = crossterm::queue!(unit, terminal::BeginSynchronizedUpdate);
    unit.extend_from_slice(frame);
    let _ = crossterm::queue!(unit, terminal::EndSynchronizedUpdate);
    unit
}

/// Number of rows the candidate hint occupies above the prompt: 1 when there is
/// something to show and the terminal is wide enough, 0 otherwise. Pure so the
/// renderer's row bookkeeping can be unit-tested without a TTY.
pub(super) fn suggestion_rows(suggestion: Option<&str>, width: usize) -> u16 {
    match suggestion {
        Some(s) if !s.is_empty() && width >= 8 => 1,
        _ => 0,
    }
}

/// Rows `clear_block` climbs from the cursor before its downward erase: the
/// tracked region (peer rows plus the block's rows up to the cursor), and —
/// only when the caller surrenders the region — the owned blank rows above it.
/// Pure so the pins bind the arithmetic without a terminal.
pub(super) fn clear_climb(keep_spare: bool, peer_rows: u16, cursor_row: u16, spare: u16) -> u16 {
    if keep_spare {
        peer_rows + cursor_row
    } else {
        peer_rows + cursor_row + spare
    }
}

/// The owned blank rows left after `clear_block`: the render path
/// (`keep_spare`) keeps them standing above the cleared region for the anchor
/// to reuse; a surrender climbed over them (see [`clear_climb`]) and absorbs
/// them. Pure, paired with [`clear_climb`].
pub(super) fn spare_after_clear(keep_spare: bool, spare: u16) -> u16 {
    if keep_spare {
        spare
    } else {
        0
    }
}

/// The shrink anchor's pure half: the rows to move before the block paints.
///
/// When the block's rows above the prompt span shrink (the candidate hint's row
/// disappears, a subagent's status row vanishes) the shipped top-anchored paint
/// would draw the span one row higher — the prompt line climbs. The fix moves
/// the writer down by the shrink amount first, so the span's bottom row keeps
/// its absolute place and the freed rows become the renderer's own blank rows.
/// When the block grows back (the hint reappears), the move goes up but only
/// over the blank rows the renderer itself owns (`spare`), never over the log.
///
/// Returns `(move_down, move_up)`; both are never positive at once, and the
/// up-move is clamped to `spare`. Pure so the pins bind the arithmetic without
/// a terminal.
pub(super) fn hint_anchor(old_above: u16, new_above: u16, spare: u16) -> (u16, u16) {
    if new_above < old_above {
        (old_above - new_above, 0)
    } else {
        let grow = new_above - old_above;
        (0, grow.min(spare))
    }
}

/// The shrink anchor's bookkeeping half: how many blank rows the renderer owns
/// after the anchor moved. A shrink frees rows into the ownership (they are
/// blank between the log and the newly anchored block); a grow that reused some
/// of them gives them back to the log's side. Pure, paired with
/// [`hint_anchor`].
pub(super) fn spare_after_anchor(old_above: u16, new_above: u16, spare: u16) -> u16 {
    if new_above < old_above {
        spare.saturating_add(old_above - new_above)
    } else {
        spare - (new_above - old_above).min(spare)
    }
}

/// What a surrendering print at rest freed above the prompt row, and where
/// the raw print seam's row count stood right after the surrender (see
/// [`PromptRenderer::surrender`] and [`PromptRenderer::reset_holding`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Hold {
    pub(super) freed: u16,
    pub(super) mark: u64,
}

impl Hold {
    /// Nothing freed: the armed zone's surrender, or a caller with no hold.
    pub(super) const NONE: Hold = Hold { freed: 0, mark: 0 };
}

/// Rows a surrendering `clear_block(false)` frees above the prompt's first
/// row: the owned blank rows, the band and the rows the last render placed
/// between them and the span (elapsed row, marker, hint — `hint_rows`). The
/// climb itself (`clear_climb`) also counts the input's wrapped rows down to
/// the cursor via `cursor_row`, but those stand at or below the prompt row
/// and are not freed above it. Pure, paired with [`clear_climb`].
pub(super) fn surrender_freed(peer_rows: u16, hint_rows: u16, spare: u16) -> u16 {
    peer_rows.saturating_add(hint_rows).saturating_add(spare)
}

/// The anchor seed after a surrendering print: the freed rows the print did
/// not refill. Seeded as the next render's `old_above`, `hint_anchor` moves
/// down by whatever exceeds the new block-above height (the prompt keeps its
/// row, the remainder becomes spare) and moves nothing when the new band is
/// at least as tall (the block grows downward). A print the seam could not
/// measure (`printed` beyond `u16::MAX`, the poison) holds nothing: an
/// undercounted print would sink the block below its old row and record
/// spare rows the screen does not have. Pure.
pub(super) fn anchor_hold(freed: u16, printed: u64) -> u16 {
    match u16::try_from(printed) {
        Ok(printed) => freed.saturating_sub(printed),
        Err(_) => 0,
    }
}

/// Physical rows `msg` occupies when printed from column 0 followed by
/// CR+LF on a terminal `width` columns wide, with each `\n` turned into
/// CR+LF (the raw print seam's own rewriting): every line takes at least one
/// row and wraps at the width. The SGR styling adds no columns. `None` when
/// the text carries another control character (a bare CR, a tab, a cursor
/// escape), whose effect on the rows is not knowable here. Pure.
pub(super) fn printed_rows(msg: &str, width: usize) -> Option<u16> {
    let width = width.max(1);
    let plain = crate::theme::strip_sgr(msg);
    let mut rows = 0u32;
    for seg in plain.split('\n') {
        if seg.chars().any(|c| c.is_control()) {
            return None;
        }
        let cols = crate::editor::str_display_width(seg);
        rows += cols.div_ceil(width).max(1) as u32;
    }
    u16::try_from(rows).ok()
}

/// The raw print seam's running count of physical rows it advanced the live
/// screen by. `raw_println` / `raw_eprintln` add each line's measured rows;
/// a print the seam cannot measure (a partial line, an unmeasurable line)
/// adds [`SEAM_POISON`], so any hold spanning it reads as unknown.
static SEAM_ROWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Added to [`SEAM_ROWS`] by an unmeasurable print: a delta past `u16::MAX`
/// makes [`anchor_hold`] hold nothing.
const SEAM_POISON: u64 = 1 << 32;

/// The seam's row count now (compared with a [`Hold`]'s mark).
pub(super) fn seam_rows() -> u64 {
    SEAM_ROWS.load(Ordering::SeqCst)
}

/// Count a complete line the seam just put on the live screen.
pub(super) fn seam_note_line(msg: &str) {
    let add = printed_rows(msg, PromptRenderer::terminal_width())
        .map(u64::from)
        .unwrap_or(SEAM_POISON);
    SEAM_ROWS.fetch_add(add, Ordering::SeqCst);
}

/// Mark the count unknown: a partial line moved the cursor by an amount the
/// seam does not track.
pub(super) fn seam_poison() {
    SEAM_ROWS.fetch_add(SEAM_POISON, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(asker: Option<&str>, tool: &str, args: serde_json::Value) -> String {
        let (response, _rx) = oneshot::channel();
        approval_text(&ApprovalRequest {
            asker: asker.map(str::to_string),
            tool_name: tool.into(),
            args,
            response,
        })
    }

    #[test]
    fn an_approval_names_the_call_and_who_asks() {
        let args = serde_json::json!({"command": "echo 日本語 > \"a b\""});
        assert_eq!(
            asked(None, "bash", args.clone()),
            format!("[tool approval] bash {args}")
        );
        assert_eq!(
            asked(Some("sub-7f3a-1"), "bash", args.clone()),
            format!("[tool approval] sub-7f3a-1 bash {args}")
        );
    }

    /// The request scrolls away above the question, and with it who asks.
    #[test]
    fn a_request_taller_than_the_screen_says_so() {
        let (response, _rx) = oneshot::channel();
        let request = ApprovalRequest {
            asker: Some("sub-1".into()),
            tool_name: "bash".into(),
            args: serde_json::json!({ "command": "x".repeat(400) }),
            response,
        };
        let line = long_request_line(&request, 40, 12).unwrap();
        assert!(line.starts_with("[request of sub-1: 12 rows;"), "{line}");
        assert_eq!(long_request_line(&request, 40, 14), None);
    }

    #[test]
    fn an_approval_cannot_carry_what_deceives_the_eye() {
        for (c, shown) in [
            ('\u{1b}', "\\u001b"), // JSON's own escape comes first.
            ('\u{7f}', "\\u{7f}"),
            ('\u{9b}', "\\u{9b}"),
            ('\u{2028}', "\\u{2028}"),
            ('\u{202e}', "\\u{202e}"),
            ('\u{200b}', "\\u{200b}"),
            ('\u{e0041}', "\\u{e0041}"),
        ] {
            let text = asked(
                None,
                "bash",
                serde_json::json!({ "command": format!("a{c}b") }),
            );
            assert_eq!(
                text,
                format!("[tool approval] bash {{\"command\":\"a{shown}b\"}}")
            );
        }
        // The name is the model's as well, and no JSON escapes it.
        assert_eq!(
            asked(None, "x\r\n\u{1b}[2Kapprove?", serde_json::json!({})),
            "[tool approval] x\\u{d}\\u{a}\\u{1b}[2Kapprove? {}"
        );
    }
}
