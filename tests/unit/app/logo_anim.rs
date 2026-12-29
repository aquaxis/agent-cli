use super::*;

#[test]
fn a_frame_saves_the_cursor_writes_the_rows_and_restores_it() {
    let rows = vec!["one".to_string(), "two".to_string()];
    let bytes = String::from_utf8(frame_bytes(&rows, 4, true, false)).unwrap();
    assert_eq!(
        bytes, "\x1b[?25l\x1b7\x1b[4A\rone\r\ntwo\r\n\x1b8",
        "the frame hides the caret, moves up, writes, restores the cursor"
    );
}

#[test]
fn the_last_frame_shows_the_caret_again() {
    let rows = vec!["x".to_string()];
    let bytes = String::from_utf8(frame_bytes(&rows, 1, false, true)).unwrap();
    assert!(bytes.ends_with("\x1b8\x1b[?25h"), "{bytes:?}");
    assert!(!bytes.contains("\x1b[?25l"), "the hide is written once");
}

#[test]
fn the_anchor_is_on_screen_only_when_it_is_below_the_cursor_and_inside_the_screen() {
    assert!(anchor_on_screen(1, 24));
    assert!(anchor_on_screen(23, 24));
    assert!(!anchor_on_screen(0, 24), "no rows above the cursor");
    assert!(!anchor_on_screen(24, 24), "the logo is above the screen");
    assert!(!anchor_on_screen(30, 24));
}
