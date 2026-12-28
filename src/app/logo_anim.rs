//! The startup logo's animation: the frames of `src/app/logo.rs` drawn on a
//! task of its own, in place above the prompt, while the prompt stays usable.
//!
//! The task owns the rows of the logo and nothing else. Each frame saves the
//! cursor (DECSC), moves up to the logo's first row, writes the rows there and
//! restores the cursor (DECRC), so the prompt's row and column — and whatever
//! was typed in it — are exactly where they were. The rows the prompt owns
//! below the logo are never written. All screen writes of the session take the
//! one screen lock (`output::lock_screen`), so a frame and a prompt repaint
//! come out one after the other and never mixed.
//!
//! The pure part — the bytes of a frame for a cursor that stands `below` rows
//! under the logo's first row — is a function of its inputs, so the tests pin
//! it without a terminal.

use super::*;

/// One frame as the bytes the animation writes: save the cursor, move up to
/// the logo's first row, write the rows (each ending in CR+LF), restore the
/// cursor, and on the last frame show the caret again. `below` is the rows
/// from the cursor up to the logo's first row. `hide` writes the caret hide
/// before the frame.
pub(super) fn frame_bytes(rows: &[String], below: usize, hide: bool, show: bool) -> Vec<u8> {
    let mut out = String::new();
    if hide {
        out.push_str("\x1b[?25l");
    }
    // Save the cursor: the prompt's caret keeps its row and its column.
    out.push_str("\x1b7");
    if below > 0 {
        out.push_str(&format!("\x1b[{below}A"));
    }
    out.push('\r');
    for row in rows {
        out.push_str(row);
        out.push_str("\r\n");
    }
    // Restore the cursor to where the prompt left it.
    out.push_str("\x1b8");
    if show {
        out.push_str("\x1b[?25h");
    }
    out.into_bytes()
}

/// Whether a frame may be drawn with the cursor `below` rows under the logo's
/// first row on a screen `height` rows tall: the logo's first row must be on
/// the screen. Pure.
pub(super) fn anchor_on_screen(below: usize, height: usize) -> bool {
    below > 0 && below < height
}

/// Run the animation to its end on the task that owns it. Every frame reads
/// the anchor again — the prompt, an echo or a printed line moves the cursor
/// down while the logo animates, and the frames follow it — and the pause
/// between frames is waited outside the screen lock, so the prompt stays free
/// while the logo animates. The animation stops early when the screen is no
/// longer one it can draw on: the scrolled view's alternate screen, a running
/// turn's zone owning the rows above the prompt, or the logo scrolled off the
/// top of the screen.
pub(super) async fn run_logo_animation(plan: LogoAnimation) {
    tracing::debug!(target: "agent_cli::app", "logo animation: {}", plan.style.name());
    let frames = logo::animation(
        plan.style,
        &plan.rows,
        plan.widest,
        plan.depth,
        plan.theme,
        plan.utf8,
        plan.seed,
    );
    let count = frames.len();
    // Hides the caret with the first frame and gives it back however the task
    // ends: the last frame shows it itself, and a task stopped early (the
    // session ending, a turn's zone taking the rows) shows it on drop.
    let mut caret = CaretGuard::default();
    for (i, (rows, delay)) in frames.iter().enumerate() {
        let last = i + 1 == count;
        let drew = {
            // The anchor is read inside the lock, so no repaint or print can
            // move the cursor between the reading and the frame's write.
            let _screen = lock_screen();
            match logo_anchor_rows() {
                Some(below) if anchor_on_screen(below, terminal_height()) && !overlay_active() => {
                    let bytes = frame_bytes(rows, below, !caret.hidden, last);
                    write_screen(&bytes);
                    caret.hidden = true;
                    caret.restored = last;
                    true
                }
                _ => false,
            }
        };
        if !drew {
            break;
        }
        if last {
            break;
        }
        if *delay > 0 {
            tokio::time::sleep(Duration::from_millis(*delay)).await;
        }
    }
}

/// The caret's state while the animation runs: hidden by the first frame,
/// shown again by the last frame, and shown on drop if the task ends before
/// the last frame (so a stopped animation never leaves the caret hidden).
#[derive(Default)]
struct CaretGuard {
    hidden: bool,
    restored: bool,
}

impl Drop for CaretGuard {
    fn drop(&mut self) {
        if self.hidden && !self.restored {
            let _screen = lock_screen();
            write_screen(b"\x1b[?25h");
        }
    }
}

/// The process-wide flag the raw loop sets while the scrolled view owns the
/// terminal.
static OVERLAY_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Record whether the scrolled view is on the alternate screen.
pub(super) fn set_overlay_active(active: bool) {
    OVERLAY_ACTIVE.store(active, Ordering::SeqCst);
}

fn overlay_active() -> bool {
    OVERLAY_ACTIVE.load(Ordering::SeqCst)
}

/// Write bytes to stdout as one unit.
fn write_screen(bytes: &[u8]) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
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
}
