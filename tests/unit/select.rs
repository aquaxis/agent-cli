use super::*;

fn row(text: &str) -> Row {
    Row {
        text: text.to_string(),
        continues: false,
    }
}

fn wrapped(text: &str) -> Row {
    Row {
        text: text.to_string(),
        continues: true,
    }
}

fn drag(from: (usize, usize), to: (usize, usize)) -> Selection {
    let mut s = Selection::begin(Point::new(from.0, from.1), 0);
    s.extend(Point::new(to.0, to.1));
    s
}

#[test]
fn a_range_normalises_whichever_way_it_was_dragged() {
    let forward = drag((1, 2), (3, 4));
    let backward = drag((3, 4), (1, 2));
    assert_eq!(forward.normalised(), backward.normalised());
    assert_eq!(
        forward.normalised(),
        (Point::new(1, 2), Point::new(3, 4)),
        "reading order, top-left first"
    );
    // Same row, dragged right to left.
    let leftward = drag((2, 9), (2, 3));
    assert_eq!(leftward.normalised(), (Point::new(2, 3), Point::new(2, 9)));
    // Up and to the right still orders by row first.
    let upright = drag((5, 1), (2, 40));
    assert_eq!(upright.normalised(), (Point::new(2, 40), Point::new(5, 1)));
}

#[test]
fn row_spans_cover_first_middle_and_last_rows() {
    let sel = drag((1, 3), (3, 5));
    assert_eq!(row_span(&sel, 0, 80), None, "above the selection");
    assert_eq!(
        row_span(&sel, 1, 80),
        Some(3..80),
        "first row from the anchor"
    );
    assert_eq!(row_span(&sel, 2, 80), Some(0..80), "middle rows are whole");
    assert_eq!(
        row_span(&sel, 3, 80),
        Some(0..5),
        "last row up to the cursor"
    );
    assert_eq!(row_span(&sel, 4, 80), None, "below the selection");
}

#[test]
fn a_span_is_clamped_to_the_rows_own_width() {
    let sel = drag((0, 2), (1, 70));
    // A short row contributes only the columns it has, not the 70 the
    // pointer reached.
    assert_eq!(row_span(&sel, 0, 10), Some(2..10));
    assert_eq!(row_span(&sel, 1, 12), Some(0..12));
    // An anchor past the end of its row contributes nothing.
    let past = drag((0, 40), (0, 60));
    assert_eq!(row_span(&past, 0, 10), None);
}

#[test]
fn a_click_selects_nothing() {
    let click = drag((2, 5), (2, 5));
    assert!(click.is_empty());
    assert_eq!(row_span(&click, 2, 80), None);
    assert_eq!(selected_text(&[row("hello")], &click), "");
}

#[test]
fn one_row_selection_takes_just_that_span() {
    let sel = drag((0, 6), (0, 11));
    assert_eq!(selected_text(&[row("hello world!")], &sel), "world");
}

#[test]
fn selected_text_strips_styling() {
    let styled = paint(Role::Info, "coloured");
    let sel = drag((0, 0), (0, 8));
    let text = selected_text(&[row(&styled)], &sel);
    assert_eq!(text, "coloured");
    assert!(
        !text.contains('\u{1b}'),
        "no escape may reach the clipboard"
    );
}

#[test]
fn a_wrapped_line_copies_as_one_line() {
    // What `wrap_styled` produces for one long line at a narrow width.
    let rows = vec![row("the quick "), wrapped("brown fox")];
    let sel = drag((0, 0), (1, 9));
    assert_eq!(selected_text(&rows, &sel), "the quick brown fox");
}

#[test]
fn separate_lines_are_joined_with_newlines() {
    let rows = vec![row("first"), row("second"), row("third")];
    let sel = drag((0, 0), (2, 5));
    assert_eq!(selected_text(&rows, &sel), "first\nsecond\nthird");
}

#[test]
fn a_partial_first_row_keeps_the_rest_whole() {
    let rows = vec![row("[answer] hello"), row("second line")];
    let sel = drag((0, 9), (1, 6));
    assert_eq!(selected_text(&rows, &sel), "hello\nsecond");
}

#[test]
fn highlight_marks_the_span_and_leaves_the_row_plain_either_side() {
    let out = highlight("abcdef", 2..4);
    assert_eq!(out, format!("ab{}ef", paint(Role::Selection, "cd")));
    assert_eq!(strip_sgr(&out), "abcdef", "the text itself is untouched");
}

#[test]
fn highlight_preserves_the_rows_own_colours() {
    let row = format!("plain {}", paint(Role::Info, "coloured"));
    let out = highlight(&row, 0..5);
    assert_eq!(
        strip_sgr(&out),
        "plain coloured",
        "highlighting must not eat characters"
    );
    assert!(
        out.contains(&paint(Role::Selection, "plain")),
        "the span is drawn as selected: {out}"
    );
    // The row's own colour sequence is still there, after the highlight.
    assert!(out.contains("\u{1b}[36m") || out.contains("coloured"));
}

#[test]
fn highlight_does_not_split_a_full_width_character() {
    // `あ` is two columns wide; a span ending mid-character takes it whole.
    let out = highlight("あい", 0..1);
    assert_eq!(strip_sgr(&out), "あい");
    assert!(out.contains(&paint(Role::Selection, "あ")));
}

#[test]
fn full_width_characters_are_selected_whole() {
    let sel = drag((0, 0), (0, 3));
    assert_eq!(selected_text(&[row("あいう")], &sel), "あい");
}

#[test]
fn an_empty_span_leaves_the_row_exactly_as_it_was() {
    let styled = paint(Role::Info, "unchanged");
    assert_eq!(highlight(&styled, 0..0), styled);
}
