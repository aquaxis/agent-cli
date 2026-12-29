//! What a key means: pure decisions, and the editing of the typed line.

use super::*;

/// Classify whether a key event should trigger a cancel during the Pending state
/// (LLM executing / tool running). Returns `true` for ESC and Ctrl-C, `false` for
/// all other keys. This is a pure function so it can be unit-tested without a TTY.
pub(super) fn is_cancel_key(key_event: &KeyEvent) -> bool {
    matches!(key_event.code, KeyCode::Esc)
        || (key_event.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key_event.code, KeyCode::Char('c')))
}

/// Whether a trimmed line is an affirmative answer to a tool-approval prompt.
/// Both input paths (the raw loop's y/N, the line loop's piped y/N) must keep
/// the same list of acceptances, so the rule lives in one pure place. Pure, so
/// it is unit-testable without a TTY.
pub(super) fn is_approval_affirmative(trimmed: &str) -> bool {
    matches!(trimmed.to_ascii_lowercase().as_str(), "y" | "yes")
}

/// The verdict a line typed at a tool-approval prompt stands for.
pub(super) fn approval_verdict(trimmed: &str) -> Verdict {
    if is_approval_affirmative(trimmed) {
        Verdict::Yes
    } else {
        Verdict::No
    }
}

/// What the input flow treats as the Enter key: the keyboard's
/// `KeyCode::Enter` — and the same key's fallback shape,
/// `Char('\u{23CE}')` (`⏎`, "return symbol"), which macOS delivers when
/// Enter is pressed with the fn key held (or through a caron dead-key
/// chord). crossterm carries that glyph as an ordinary character press,
/// so without this classification it fell through to the dispatch's Char
/// arm and was typed into the line instead of submitting the prompt
/// ("input not executed, just newline"). A press counts; any modifiers
/// ride (fn does not surface in them, and Shift+Enter keeps its shipped
/// meaning), but a Release never does. Pure, so the gate is
/// unit-testable without a TTY.
pub(super) fn is_prompt_enter_event(key_event: &KeyEvent) -> bool {
    matches!(key_event.code, KeyCode::Enter | KeyCode::Char('\u{23CE}'))
        && key_event.kind != crossterm::event::KeyEventKind::Release
}

/// Whether the mid-turn (Pending) editing arm serves the key through the
/// shared editor dispatch: any press except `Tab` — the completion the arm
/// above serves — and Enter in every shape `is_prompt_enter_event` names
/// (the plain key and the ⏎ glyph alike). Enter never gets this far: it is
/// routed before (`route_submission`), because the dispatch's Enter arm
/// consumes the buffer and a line that is refused must stay typed. Pure, so
/// the gate is unit-testable without a TTY.
pub(super) fn pending_edit_dispatch_key(key_event: &KeyEvent) -> bool {
    key_event.kind != crossterm::event::KeyEventKind::Release
        && !matches!(key_event.code, KeyCode::Tab)
        && !is_prompt_enter_event(key_event)
}

/// What the loop does after a key.
pub(super) enum KeyAction {
    /// Continue editing (prompt was redrawn).
    Continue,
    /// Submit the current line content.
    Submit(String),
    /// Clear the current line (Ctrl+C or Escape).
    ClearLine,
    /// EOF / quit signal.
    Eof,
}

/// Edit the line with a key, or navigate the history (`ReplState`'s, as a
/// slice). Returns `Some(action)` indicating what to do next.
pub(super) fn handle_key(
    key_event: KeyEvent,
    input: &mut InputState,
    history: &[String],
) -> Option<KeyAction> {
    // Ignore key release events (Windows sends both press and release)
    if key_event.kind == crossterm::event::KeyEventKind::Release {
        return None;
    }

    let ctrl = key_event.modifiers.contains(KeyModifiers::CONTROL);

    match key_event.code {
        KeyCode::Enter | KeyCode::Char('\u{23CE}') if is_prompt_enter_event(&key_event) => {
            // Enter in its shapes (`is_prompt_enter_event` names them: the
            // plain key and the fn+Enter ⏎ glyph macOS delivers instead)
            // reaches only this arm, so the fallback glyph can never fall
            // through to the Char arm and be typed into the line. A bare
            // Enter (an Enter-only input) is ignored: the guard
            // sits at the editor's Enter arm, before `submit()`, so the
            // empty submit touches no state — no history write, no queue
            // effect, no redraw side effects — in every prompt state this
            // arm serves. A whitespace-only line still submits (the guard
            // suppresses the empty string only).
            if input.line.is_empty() {
                return None;
            }
            let line = input.submit();
            Some(KeyAction::Submit(line))
        }
        KeyCode::Char(c) if ctrl => handle_ctrl_key(c, input),
        KeyCode::Char(c) => {
            input.insert_char(c);
            Some(KeyAction::Continue)
        }
        KeyCode::Backspace => {
            input.backspace();
            Some(KeyAction::Continue)
        }
        KeyCode::Delete => {
            input.delete();
            Some(KeyAction::Continue)
        }
        KeyCode::Left => {
            input.move_left();
            Some(KeyAction::Continue)
        }
        KeyCode::Right => {
            input.move_right();
            Some(KeyAction::Continue)
        }
        KeyCode::Home => {
            input.move_home();
            Some(KeyAction::Continue)
        }
        KeyCode::End => {
            input.move_end();
            Some(KeyAction::Continue)
        }
        KeyCode::Up => {
            // History navigation: move to older entry
            input.navigate_up(history);
            Some(KeyAction::Continue)
        }
        KeyCode::Down => {
            // History navigation: move to newer entry
            input.navigate_down(history);
            Some(KeyAction::Continue)
        }
        KeyCode::Esc => {
            // Escape: exit history browse if browsing, otherwise clear line
            if input.history_index.is_some() {
                input.exit_history();
                Some(KeyAction::Continue)
            } else {
                input.clear_line();
                Some(KeyAction::ClearLine)
            }
        }
        KeyCode::Tab => {
            // Completion is handled by the raw-mode loop before this point (it
            // needs the custom-command list); reaching here means there was
            // nothing to complete, so just redraw.
            Some(KeyAction::Continue)
        }
        _ => None,
    }
}

/// [`handle_key`] for a character typed with Ctrl.
fn handle_ctrl_key(c: char, input: &mut InputState) -> Option<KeyAction> {
    match c {
        'a' => {
            input.move_home();
            Some(KeyAction::Continue)
        }
        'e' => {
            input.move_end();
            Some(KeyAction::Continue)
        }
        'c' => {
            // Ctrl+C: raw mode suppresses the terminal's SIGINT, so handle it
            // explicitly. With pending input, first clear the line; on an empty
            // line, exit cleanly (matches the documented "Ctrl+C ... exit" and
            // the previous cooked-mode SIGINT behavior).
            if input.line.is_empty() {
                Some(KeyAction::Eof)
            } else {
                input.clear_line();
                Some(KeyAction::ClearLine)
            }
        }
        'd' => {
            // Ctrl+D: EOF if line is empty, otherwise no-op
            if input.line.is_empty() {
                Some(KeyAction::Eof)
            } else {
                Some(KeyAction::Continue)
            }
        }
        _ => None,
    }
}
