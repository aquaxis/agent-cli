//! The print seam of the REPL: every message that reaches the terminal outside
//! the prompt block goes through here.

use super::*;

/// In raw mode, the terminal does not convert LF to CR+LF. These helpers ensure
/// line endings include CR so the cursor returns to column 0 after each newline.
///
/// They are also the single seam every REPL message passes through, so each one
/// tees into the session transcript (`scroll.rs`) before the CR+LF rewriting —
/// the transcript holds the lines as they appear on screen, styling included.
/// When no transcript is installed (piped input, `serve`, the scrollback turned
/// off) recording is a no-op and nothing is allocated.
///
/// A message printed while an answer streams is recorded above the line still
/// being streamed. The text of the turn itself goes through the `stream_*` pair
/// below instead: a whole line of it closes the streamed one.
///
/// Print a string to stdout, replacing LF with CR+LF, then append CR+LF.
pub(super) fn raw_println(raw: bool, msg: &str) {
    crate::scroll::record_message(msg);
    put_out_line(raw, msg);
}

/// [`raw_println`] for the display task: the line belongs to the turn.
pub(super) fn stream_println(raw: bool, msg: &str) {
    crate::scroll::record_line(msg);
    put_out_line(raw, msg);
}

/// The screen half of the two above.
fn put_out_line(raw: bool, msg: &str) {
    if zone_armed() {
        // The armed zone owns the screen: the record is the sole truth and
        // the beat will surface this line with its next repaint.
        return;
    }
    if raw {
        let out = msg.replace('\n', "\r\n");
        let _ = std::io::stdout().write_all(out.as_bytes());
        let _ = std::io::stdout().write_all(b"\r\n");
        let _ = std::io::stdout().flush();
        seam_note_line(msg);
    } else {
        println!("{}", msg);
        seam_poison();
    }
}

/// Print a string to stdout, replacing LF with CR+LF (no trailing newline added).
pub(super) fn raw_print_str(raw: bool, msg: &str) {
    crate::scroll::record(msg);
    if zone_armed() {
        return;
    }
    if raw {
        let out = msg.replace('\n', "\r\n");
        let _ = std::io::stdout().write_all(out.as_bytes());
        let _ = std::io::stdout().flush();
    } else {
        print!("{}", msg);
        let _ = std::io::stdout().flush();
    }
    seam_poison();
}

/// Print a string to stderr, replacing LF with CR+LF, then append CR+LF.
pub(super) fn raw_eprintln(raw: bool, msg: &str) {
    crate::scroll::record_message(msg);
    put_err_line(raw, msg);
}

/// [`raw_eprintln`] for the display task: the line belongs to the turn.
pub(super) fn stream_eprintln(raw: bool, msg: &str) {
    crate::scroll::record_line(msg);
    put_err_line(raw, msg);
}

/// The screen half of the two above.
fn put_err_line(raw: bool, msg: &str) {
    if zone_armed() {
        return;
    }
    if raw {
        let out = msg.replace('\n', "\r\n");
        let _ = std::io::stderr().write_all(out.as_bytes());
        let _ = std::io::stderr().write_all(b"\r\n");
        let _ = std::io::stderr().flush();
        seam_note_line(msg);
    } else {
        eprintln!("{}", msg);
        seam_poison();
    }
}

/// Print a string to stderr, replacing LF with CR+LF (no trailing newline added).
pub(super) fn raw_eprint(raw: bool, msg: &str) {
    crate::scroll::record(msg);
    if zone_armed() {
        return;
    }
    if raw {
        let out = msg.replace('\n', "\r\n");
        let _ = std::io::stderr().write_all(out.as_bytes());
        let _ = std::io::stderr().flush();
    } else {
        eprint!("{}", msg);
    }
    seam_poison();
}
