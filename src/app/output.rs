//! The print seam of the REPL: every message that reaches the terminal outside
//! the prompt block goes through here.

use super::*;

/// The one screen's write order: a frame of the logo's animation, a prompt
/// repaint and a printed line never interleave, so a frame is never cut by a
/// repaint and a repaint never lands inside a frame. Re-entrant within a
/// thread (the outermost take owns the mutex and keeps it until it drops), so a
/// writer that calls another writer keeps the order.
pub(super) struct ScreenGuard {
    /// The nesting depth this guard was taken at (1 is the outermost).
    /// Only a test reads it, and only here is it known: so it stays, and the
    /// production build is told that nobody reads it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) depth: usize,
}

static SCREEN: std::sync::Mutex<()> = std::sync::Mutex::new(());

thread_local! {
    /// The mutex guard the outermost `lock_screen` took on this thread, and the
    /// nesting depth above it.
    static SCREEN_HELD: std::cell::RefCell<(usize, Option<std::sync::MutexGuard<'static, ()>>)> =
        const { std::cell::RefCell::new((0, None)) };
}

/// Take the screen for the rest of this scope: one whole frame, one printed
/// line, one repaint. Nested takes in the same thread do not block.
///
/// The order of the locks: the indicator, the screen, the zone (`lock_zone`),
/// then the transcript and the standard streams. Never ask for the screen while
/// holding the zone.
pub(super) fn lock_screen() -> ScreenGuard {
    let depth = SCREEN_HELD.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.0 == 0 {
            state.1 = Some(SCREEN.lock().unwrap_or_else(|e| e.into_inner()));
        }
        state.0 += 1;
        state.0
    });
    ScreenGuard { depth }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        SCREEN_HELD.with(|cell| {
            let mut state = cell.borrow_mut();
            state.0 -= 1;
            if state.0 == 0 {
                // The outermost guard: hand the screen back.
                state.1 = None;
            }
        });
    }
}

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
    let _screen = lock_screen();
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
    let _screen = lock_screen();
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
    let _screen = lock_screen();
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
    let _screen = lock_screen();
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
