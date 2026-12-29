use super::*;
use crate::editor::str_display_width;
use crate::theme::{paint, strip_sgr, Role};

impl Transcript {
    /// Lines currently held. The display reads the transcript through
    /// [`marked_rows`], which counts wrapped rows, so the line count is only
    /// ever asked for in tests.
    pub(crate) fn len(&self) -> usize {
        self.lines.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

/// Stop recording and drop the buffer. The REPL installs the transcript for
/// the life of the process, so this exists for the tests that share the handle.
pub(crate) fn uninstall() {
    {
        let mut owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
        *owner = None;
    }
    with_lock(|slot| *slot = None);
}

/// The process-wide transcript is shared state, and the tests that install one
/// run in the same process as every other test. They take this lock so they
/// cannot interleave with each other; [`OWNER`] keeps the tests that write
/// *indirectly*, through the `raw_*` writers, out of their transcript.
pub(crate) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// The drawn text of the slice, which is what most assertions are about.
fn texts(t: &Transcript, cols: usize, rows: usize, offset: usize) -> Vec<String> {
    marked_rows(t, cols, rows, offset)
        .into_iter()
        .map(|r| r.text)
        .collect()
}

fn transcript(lines: &[&str]) -> Transcript {
    let mut t = Transcript::new(100);
    for l in lines {
        t.record_line(l);
    }
    t
}

#[test]
fn transcript_records_lines_in_write_order() {
    let t = transcript(&["first", "second", "third"]);
    assert_eq!(
        t.lines().collect::<Vec<_>>(),
        vec!["first", "second", "third"]
    );
}

#[test]
fn a_chunk_without_a_newline_leaves_the_line_open_for_the_next_one() {
    let mut t = Transcript::new(100);
    // How streamed answer text arrives: fragments, then a terminator.
    t.record("the ");
    t.record("answer");
    t.record(" text\n");
    t.record("next line\n");
    assert_eq!(
        t.lines().collect::<Vec<_>>(),
        vec!["the answer text", "next line"]
    );
}

#[test]
fn a_message_inside_a_stream_keeps_its_own_rows_and_the_streamed_line_whole() {
    let mut t = Transcript::new(100);
    t.record("[answer]\n");
    t.record("the ans");
    t.record_message("> /tools");
    t.record_message("tools: bash\nread");
    t.record("wer goes on\n");
    assert_eq!(
        t.lines().collect::<Vec<_>>(),
        vec![
            "[answer]",
            "> /tools",
            "tools: bash",
            "read",
            "the answer goes on"
        ]
    );
    // With no line open a message is an ordinary line.
    t.record_message("[info] done");
    t.record("next");
    assert_eq!(t.lines().last(), Some("next"));
    // A cancelled stream's line is closed, so what follows goes below it.
    t.close_line();
    t.record_message("[info] cancelled by user");
    assert_eq!(
        t.lines().rev().take(2).collect::<Vec<_>>(),
        vec!["[info] cancelled by user", "next"]
    );
}

#[test]
fn a_message_inside_a_stream_respects_the_line_limit() {
    let mut t = Transcript::new(2);
    t.record("open");
    t.record_message("one\ntwo\nthree");
    t.record(" line");
    assert_eq!(t.lines().collect::<Vec<_>>(), vec!["three", "open line"]);
}

#[test]
fn a_chunk_splits_on_embedded_newlines_without_a_trailing_blank() {
    let mut t = Transcript::new(100);
    t.record("one\ntwo\n");
    assert_eq!(t.lines().collect::<Vec<_>>(), vec!["one", "two"]);
    // A lone newline closes the open line and prints a blank row.
    let mut t2 = Transcript::new(100);
    t2.record("open");
    t2.record("\n");
    t2.record("\n");
    assert_eq!(t2.lines().collect::<Vec<_>>(), vec!["open", ""]);
}

#[test]
fn record_line_closes_the_open_line() {
    let mut t = Transcript::new(100);
    t.record("partial");
    t.record_line(" echoed");
    t.record_line("after");
    assert_eq!(
        t.lines().collect::<Vec<_>>(),
        vec!["partial echoed", "after"]
    );
}

#[test]
fn the_ring_evicts_the_oldest_lines_at_the_cap() {
    let mut t = Transcript::new(3);
    for i in 0..6 {
        t.record_line(&format!("line {i}"));
    }
    assert_eq!(t.len(), 3);
    assert_eq!(
        t.lines().collect::<Vec<_>>(),
        vec!["line 3", "line 4", "line 5"]
    );
}

#[test]
fn a_zero_cap_records_nothing() {
    let mut t = Transcript::new(0);
    t.record_line("dropped");
    t.record("also dropped");
    assert!(t.is_empty());
    assert_eq!(total_rows(&t, 80), 0);
}

#[test]
fn wrap_styled_matches_the_plain_wrap_for_plain_text() {
    for (text, cols) in [("hello world", 5), ("abcdef", 3), ("", 10), ("ab", 10)] {
        assert_eq!(
            wrap_styled(text, cols),
            crate::editor::wrap_display(text, cols),
            "text {text:?} at {cols} cols"
        );
    }
}

#[test]
fn wrap_styled_never_splits_a_wide_character() {
    let rows = wrap_styled("日本語テキスト", 5);
    for row in &rows {
        assert!(str_display_width(row) <= 5);
    }
    assert_eq!(rows.concat(), "日本語テキスト");
}

#[test]
fn wrap_styled_reopens_the_style_on_every_row_and_closes_it() {
    let line = paint(Role::ToolName, "abcdefgh");
    let rows = wrap_styled(&line, 3);
    assert_eq!(rows.len(), 3);
    for row in &rows {
        assert!(row.starts_with('\u{1b}'), "row must re-open the style");
        assert!(row.ends_with(RESET), "row must close its own style");
        // The escape sequences cost no column.
        assert!(str_display_width(&strip_sgr(row)) <= 3);
    }
    assert_eq!(
        rows.iter().map(|r| strip_sgr(r)).collect::<Vec<_>>(),
        vec!["abc", "def", "gh"]
    );
}

#[test]
fn wrap_styled_leaves_a_closed_line_alone() {
    // A line whose style is already closed needs no extra reset.
    let line = format!("{}{}", paint(Role::Info, "ok"), " tail");
    let rows = wrap_styled(&line, 40);
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].ends_with(&format!("{RESET}{RESET}")));
    assert_eq!(strip_sgr(&rows[0]), "ok tail");
}

#[test]
fn the_visible_slice_ends_offset_rows_above_the_end() {
    let t = transcript(&["a", "b", "c", "d", "e"]);
    assert_eq!(texts(&t, 80, 3, 0), vec!["c", "d", "e"]);
    assert_eq!(texts(&t, 80, 3, 1), vec!["b", "c", "d"]);
    assert_eq!(texts(&t, 80, 3, 2), vec!["a", "b", "c"]);
    // Past the start there is simply less to show.
    assert_eq!(texts(&t, 80, 3, 4), vec!["a"]);
    assert!(texts(&t, 80, 0, 0).is_empty());
}

#[test]
fn the_visible_slice_counts_wrapped_rows_not_lines() {
    let t = transcript(&["abcdef", "gh"]);
    // At 3 columns the first line is two rows: "abc", "def".
    assert_eq!(total_rows(&t, 3), 3);
    assert_eq!(texts(&t, 3, 2, 0), vec!["def", "gh"]);
    assert_eq!(texts(&t, 3, 2, 1), vec!["abc", "def"]);
}

#[test]
fn max_offset_is_what_does_not_fit_on_the_screen() {
    let t = transcript(&["a", "b", "c", "d", "e"]);
    assert_eq!(max_offset(&t, 80, 3), 2);
    assert_eq!(max_offset(&t, 80, 5), 0);
    assert_eq!(max_offset(&t, 80, 9), 0);
    // Narrower terminal, more wrapped rows, more to scroll through.
    let wide = transcript(&["abcdef", "ghijkl"]);
    assert_eq!(max_offset(&wide, 3, 2), 2);
}

#[test]
fn body_rows_leaves_room_for_the_prompt_and_saturates_when_short() {
    assert_eq!(body_rows(24, 1), 23);
    assert_eq!(body_rows(24, 3), 21);
    assert_eq!(body_rows(2, 3), 0);
    assert_eq!(body_rows(0, 1), 0);
}

#[test]
fn the_wheel_activates_steps_and_clamps_at_the_top() {
    let mut v = ScrollView::default();
    assert!(!v.is_active());
    assert!(v.scroll(STEP as isize, 10));
    assert_eq!(v.offset(), 3);
    assert!(v.is_active());
    assert!(v.scroll(STEP as isize, 10));
    assert!(v.scroll(STEP as isize, 10));
    assert!(v.scroll(STEP as isize, 10));
    assert_eq!(v.offset(), 10, "clamped to max_offset");
    assert!(
        !v.scroll(STEP as isize, 10),
        "no move means no repaint is needed"
    );
}

#[test]
fn scrolling_back_to_the_bottom_leaves_the_scrolled_view() {
    let mut v = ScrollView::default();
    v.scroll(6, 10);
    assert!(v.scroll(-(STEP as isize), 10));
    assert_eq!(v.offset(), 3);
    assert!(v.scroll(-(STEP as isize), 10));
    assert_eq!(v.offset(), 0);
    assert!(!v.is_active(), "offset 0 is the live view");
    assert!(!v.scroll(-(STEP as isize), 10), "clamped at the bottom");
    v.scroll(3, 10);
    v.reset();
    assert!(!v.is_active());
}

#[test]
fn nothing_to_scroll_means_the_wheel_does_nothing() {
    let t = transcript(&["only", "two"]);
    let mut v = ScrollView::default();
    assert!(!v.scroll(STEP as isize, max_offset(&t, 80, 24)));
    assert!(!v.is_active());
}

#[test]
fn a_width_change_reflows_the_view() {
    let t = transcript(&["aaaaaaaaaa"]);
    assert_eq!(texts(&t, 10, 5, 0), vec!["aaaaaaaaaa"]);
    assert_eq!(
        texts(&t, 4, 5, 0),
        vec!["aaaa", "aaaa", "aa"],
        "the same line reflows when the terminal narrows"
    );
}

#[test]
fn the_process_handle_records_only_while_installed() {
    let _guard = test_lock();
    uninstall();
    record_line("dropped on the floor");
    assert!(with(|t| t.len()).is_none());

    install(10);
    record_line("kept");
    record("partial");
    record(" line\n");
    let lines = with(|t| t.lines().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
    assert_eq!(lines, vec!["kept", "partial line"]);
    uninstall();
}

#[test]
fn installing_with_a_zero_cap_keeps_nothing() {
    let _guard = test_lock();
    install(0);
    record_line("dropped");
    assert_eq!(with(|t| t.len()), Some(0));
    uninstall();
}
