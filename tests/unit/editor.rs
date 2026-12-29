use super::*;

// --- One-line text helpers (progress indicator / turn label) ---

#[test]
fn flatten_one_line_replaces_control_characters_with_single_spaces() {
    assert_eq!(flatten_one_line("a\nb\tc"), "a b c");
    assert_eq!(flatten_one_line("a\r\n\r\nb"), "a b");
    assert_eq!(flatten_one_line("  padded  \n"), "padded");
    assert_eq!(flatten_one_line("plain text"), "plain text");
    assert_eq!(flatten_one_line("\n\n"), "");
}

#[test]
fn truncate_display_keeps_text_that_already_fits() {
    assert_eq!(truncate_display("hello", 10), "hello");
    // Exactly the budget: no ellipsis.
    assert_eq!(truncate_display("hello", 5), "hello");
}

#[test]
fn truncate_display_cuts_with_an_ellipsis() {
    let out = truncate_display("hello world", 8);
    assert_eq!(out, "hello w…");
    assert_eq!(str_display_width(&out), 8);
}

#[test]
fn truncate_display_cuts_cjk_on_a_column_boundary() {
    // Each character is two columns wide: a budget of 7 leaves room for
    // three of them plus the ellipsis (6 + 1 columns).
    let out = truncate_display("日本語テキスト", 7);
    assert_eq!(out, "日本語…");
    assert!(str_display_width(&out) <= 7);
}

#[test]
fn truncate_display_handles_degenerate_widths() {
    assert_eq!(truncate_display("hello", 0), "");
    // One column: only the ellipsis fits.
    assert_eq!(truncate_display("hello", 1), "…");
    assert_eq!(truncate_display("", 0), "");
}

#[test]
fn wrap_display_breaks_on_newlines_and_width() {
    assert_eq!(wrap_display("one\ntwo", 10), vec!["one", "two"]);
    // Long line wrapped instead of cut: no text is lost.
    assert_eq!(wrap_display("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
    // Blank lines are preserved as empty rows.
    assert_eq!(wrap_display("a\n\nb", 4), vec!["a", "", "b"]);
    assert_eq!(wrap_display("", 4), vec![""]);
    assert!(wrap_display("anything", 0).is_empty());
}

#[test]
fn wrap_display_never_splits_a_wide_character() {
    // Three columns cannot hold two full-width characters.
    let rows = wrap_display("日本語", 3);
    assert_eq!(rows, vec!["日", "本", "語"]);
    for r in wrap_display("日本語テキスト", 5) {
        assert!(str_display_width(&r) <= 5, "row too wide: {r:?}");
    }
}

#[test]
fn wrap_display_flattens_tabs_and_control_characters() {
    assert_eq!(wrap_display("a\tb", 10), vec!["a b"]);
    assert_eq!(wrap_display("a\r\nb", 10), vec!["a", "b"]);
}

#[test]
fn insert_char_appends_at_cursor() {
    let mut s = InputState::new();
    s.insert_char('a');
    s.insert_char('b');
    assert_eq!(s.line, "ab");
    assert_eq!(s.cursor, 2);
}

#[test]
fn insert_char_midline() {
    let mut s = InputState::new();
    s.insert_char('a');
    s.insert_char('c');
    s.cursor = 1;
    s.insert_char('b');
    assert_eq!(s.line, "abc");
    assert_eq!(s.cursor, 2);
}

#[test]
fn backspace_deletes_char_before_cursor() {
    let mut s = InputState::new();
    s.insert_char('a');
    s.insert_char('b');
    assert!(s.backspace());
    assert_eq!(s.line, "a");
    assert_eq!(s.cursor, 1);
}

#[test]
fn backspace_at_beginning_is_noop() {
    let mut s = InputState::new();
    assert!(!s.backspace());
}

#[test]
fn delete_removes_char_at_cursor() {
    let mut s = InputState::new();
    s.insert_char('a');
    s.insert_char('b');
    s.cursor = 0;
    assert!(s.delete());
    assert_eq!(s.line, "b");
    assert_eq!(s.cursor, 0);
}

#[test]
fn delete_at_end_is_noop() {
    let mut s = InputState::new();
    s.insert_char('a');
    assert!(!s.delete());
}

#[test]
fn move_left_right_home_end() {
    let mut s = InputState::new();
    s.insert_char('a');
    s.insert_char('b');
    s.insert_char('c');
    assert_eq!(s.cursor, 3);
    s.move_left();
    assert_eq!(s.cursor, 2);
    s.move_right();
    assert_eq!(s.cursor, 3);
    s.move_home();
    assert_eq!(s.cursor, 0);
    s.move_end();
    assert_eq!(s.cursor, 3);
}

#[test]
fn navigate_up_saves_draft_and_selects_newest() {
    let mut s = InputState::new();
    let history = vec!["old1".into(), "old2".into(), "recent".into()];
    s.insert_char('d');
    s.insert_char('r');
    s.insert_char('a');
    s.insert_char('f');
    s.insert_char('t');
    s.navigate_up(&history);
    assert_eq!(s.line, "recent");
    assert_eq!(s.history_index, Some(2));
    assert_eq!(s.saved_draft, Some("draft".to_string()));
    assert_eq!(s.cursor, 6); // cursor at end
}

#[test]
fn navigate_up_then_down_restores_draft() {
    let mut s = InputState::new();
    let history = vec!["old1".into(), "old2".into()];
    s.insert_char('x');
    s.navigate_up(&history);
    assert_eq!(s.line, "old2");
    s.navigate_down(&history);
    assert_eq!(s.line, "x");
    assert_eq!(s.history_index, None);
    assert_eq!(s.saved_draft, None);
}

#[test]
fn navigate_up_multiple_times() {
    let mut s = InputState::new();
    let history = vec!["first".into(), "second".into(), "third".into()];
    s.navigate_up(&history);
    assert_eq!(s.line, "third");
    assert_eq!(s.history_index, Some(2));
    s.navigate_up(&history);
    assert_eq!(s.line, "second");
    assert_eq!(s.history_index, Some(1));
    s.navigate_up(&history);
    assert_eq!(s.line, "first");
    assert_eq!(s.history_index, Some(0));
    // Already at oldest, stays.
    s.navigate_up(&history);
    assert_eq!(s.line, "first");
    assert_eq!(s.history_index, Some(0));
}

#[test]
fn navigate_up_on_empty_history_is_noop() {
    let mut s = InputState::new();
    let history: Vec<String> = vec![];
    s.insert_char('a');
    s.navigate_up(&history);
    assert_eq!(s.line, "a");
    assert_eq!(s.history_index, None);
}

#[test]
fn navigate_down_at_bottom_is_noop() {
    let mut s = InputState::new();
    let history = vec!["old".into()];
    s.navigate_down(&history);
    assert_eq!(s.line, "");
    assert_eq!(s.history_index, None);
}

#[test]
fn submit_clears_state_and_returns_line() {
    let mut s = InputState::new();
    s.insert_char('h');
    s.insert_char('i');
    s.saved_draft = Some("draft".into());
    s.history_index = Some(0);
    let line = s.submit();
    assert_eq!(line, "hi");
    assert_eq!(s.line, "");
    assert_eq!(s.cursor, 0);
    assert_eq!(s.history_index, None);
    assert_eq!(s.saved_draft, None);
}

#[test]
fn clear_line_resets_everything() {
    let mut s = InputState::new();
    s.insert_char('x');
    s.navigate_up(&["old".into()]);
    s.clear_line();
    assert_eq!(s.line, "");
    assert_eq!(s.cursor, 0);
    assert_eq!(s.history_index, None);
    assert_eq!(s.saved_draft, None);
}

#[test]
fn up_then_submit_then_up_starts_from_newest() {
    let mut s = InputState::new();
    let history = vec!["a".into(), "b".into()];
    s.navigate_up(&history);
    assert_eq!(s.line, "b");
    let submitted = s.submit();
    assert_eq!(submitted, "b");
    // After submit, history browsing resets; pressing ↑ again goes to newest.
    s.navigate_up(&history);
    assert_eq!(s.line, "b");
    assert_eq!(s.history_index, Some(1));
}

#[test]
fn up_twice_then_down_once() {
    let mut s = InputState::new();
    let history = vec!["first".into(), "second".into(), "third".into()];
    s.navigate_up(&history); // -> third (index 2)
    s.navigate_up(&history); // -> second (index 1)
    assert_eq!(s.line, "second");
    s.navigate_down(&history); // -> third (index 2)
    assert_eq!(s.line, "third");
}

#[test]
fn exit_history_restores_draft() {
    let mut s = InputState::new();
    let history = vec!["old".into()];
    s.insert_char('x');
    s.navigate_up(&history);
    assert_eq!(s.line, "old");
    s.exit_history();
    assert_eq!(s.line, "x");
    assert!(s.history_index.is_none());
}

#[test]
fn exit_history_when_not_browsing_is_noop() {
    let mut s = InputState::new();
    s.insert_char('x');
    s.exit_history();
    assert_eq!(s.line, "x");
    assert!(s.history_index.is_none());
}

// Tests for consecutive-duplicate dedup during navigation These tests verify
// that navigate_up/navigate_down work correctly with deduplicated history
// snapshots (as constructed by app/history.rs's dedup_consecutive).

#[test]
fn navigate_up_skips_consecutive_duplicates() {
    // After dedup_consecutive, ["a", "a", "b"] becomes ["a", "b"]
    let mut s = InputState::new();
    let history = vec!["a".into(), "b".into()]; // already deduplicated
    s.navigate_up(&history);
    assert_eq!(s.line, "b");
    s.navigate_up(&history);
    assert_eq!(s.line, "a");
    // "a" appears only once in the deduplicated snapshot
}

#[test]
fn navigate_up_all_same_entries() {
    // After dedup_consecutive, ["x", "x", "x"] becomes ["x"]
    let mut s = InputState::new();
    let history = vec!["x".into()]; // already deduplicated
    s.insert_char('d');
    s.navigate_up(&history);
    assert_eq!(s.line, "x");
    // Pressing up again stays at the only entry
    s.navigate_up(&history);
    assert_eq!(s.line, "x");
    assert_eq!(s.history_index, Some(0));
}

// display_cursor tests

#[test]
fn display_cursor_ascii() {
    let mut s = InputState::new();
    s.insert_char('a');
    s.insert_char('b');
    s.insert_char('c');
    assert_eq!(s.display_cursor(), 3);
}

#[test]
fn display_cursor_midline_ascii() {
    let mut s = InputState::new();
    s.insert_char('a');
    s.insert_char('b');
    s.insert_char('c');
    s.cursor = 1; // between 'a' and 'b'
    assert_eq!(s.display_cursor(), 1);
}

#[test]
fn display_cursor_cjk_fullwidth() {
    let mut s = InputState::new();
    // CJK character 'あ' is 3 bytes in UTF-8, display width 2
    s.line = "あb".to_string();
    s.cursor = 3; // byte offset after 'あ' (3 bytes), before 'b'
    assert_eq!(s.display_cursor(), 2); // 'あ' occupies 2 columns
}

#[test]
fn display_cursor_cjk_at_beginning() {
    let mut s = InputState::new();
    s.line = "あb".to_string();
    s.cursor = 0;
    assert_eq!(s.display_cursor(), 0);
}

#[test]
fn display_cursor_cjk_at_end() {
    let mut s = InputState::new();
    s.line = "あb".to_string();
    s.cursor = s.line.len(); // after 'b'
    assert_eq!(s.display_cursor(), 3); // 2 (あ) + 1 (b) = 3
}

#[test]
fn display_cursor_multiple_cjk() {
    let mut s = InputState::new();
    s.line = "あい".to_string(); // two CJK chars, each width 2
    s.cursor = 3; // after 'あ', before 'い'
    assert_eq!(s.display_cursor(), 2);
}

#[test]
fn display_width_ascii() {
    let mut s = InputState::new();
    s.line = "abc".to_string();
    assert_eq!(str_display_width(&s.line), 3);
}

#[test]
fn display_width_cjk() {
    let mut s = InputState::new();
    s.line = "あい".to_string();
    assert_eq!(str_display_width(&s.line), 4); // 2 chars × 2 columns each
}

#[test]
fn str_display_width_ascii_cjk_and_mixed() {
    assert_eq!(str_display_width(""), 0);
    assert_eq!(str_display_width("> "), 2);
    assert_eq!(str_display_width("hello"), 5);
    assert_eq!(str_display_width("あいう"), 6); // 3 × 2
    assert_eq!(str_display_width("aあb"), 4); // 1 + 2 + 1
}

#[test]
fn display_width_mixed_ascii_and_cjk() {
    let mut s = InputState::new();
    s.line = "ab漢字cd".to_string();
    // a,b = 2 ; 漢,字 = 4 ; c,d = 2 => 8
    assert_eq!(str_display_width(&s.line), 8);
}
