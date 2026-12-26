//! Drawing the prompt block on whichever screen is up: the live one or the
//! scrolled one. The renderers themselves are in `prompt.rs` and `overlay.rs`.

use super::*;

/// The prompt's colour for a line that is being typed or echoed: a line that
/// will be run in the shell is marked with the same yellow bold that the
/// approval prompt uses, so "this is not going to the model" is visible before
/// `Enter` is pressed.
pub(super) fn prompt_line_role(line: &str, shell_enabled: bool) -> Role {
    if shell_enabled && line.trim_start().starts_with('!') {
        Role::Confirm
    } else {
        Role::PromptSymbol
    }
}

/// The scrolled-view marker: the text the pinned block shows while the wheel's
/// view has moved off the bottom of the log — one row immediately above the
/// prompt block's first row. The marker points at the log continuing below the
/// view.
pub(super) const SCROLLED_MARK: &str = "Message below";

/// Rows the scrolled-view marker adds to the pinned block's footprint: one
/// while the view is off the bottom, none once it is back. The drawer and the
/// wheel/drag budgets all ask this, so they agree on where the body ends. Pure
/// so the sites share one arithmetic.
pub(super) fn scrolled_marker_rows(view_active: bool) -> u16 {
    u16::from(view_active)
}

/// Terminal height in rows, with the same fallback as the width helper.
pub(super) fn terminal_height() -> usize {
    terminal::size()
        .map(|(_, h)| h as usize)
        .unwrap_or(24)
        .max(1)
}

/// What the scrolled-view Esc-return redraws the prompt with, per input-loop
/// state.
///
/// The decision is the seam, not the arm: the arm's `Esc` branch redraws with
/// whatever this answers, so the pin binds it here — a `!is_pending()` gate
/// (`None` for `Pending`) would fail it. Every state redraws: mid-turn the
/// prompt draws beneath the streamed output while the turn keeps running, the
/// clock coming back with the screen through the tick's in-place repaint.
pub(super) fn esc_return_redraw(prompt_state: &PromptState) -> Option<(Role, &'static str)> {
    Some(prompt_state.prompt())
}

/// The subagent rows as they stand now, for either screen. The registry is
/// read for them when `fresh`; the beats in between go without
/// ([`PeerReading::recent`]), while the elapsed times, the spinner and what the
/// team says of its sub-agents are always current.
pub(super) fn compose_peer_lines(
    reading: &mut PeerReading,
    state: &ReplState,
    fresh: bool,
) -> Vec<String> {
    let children = if fresh {
        reading.read(&state.registry_dir, &state.id)
    } else {
        reading.recent(&state.registry_dir, &state.id)
    };
    peer_lines_of(
        children,
        state.team.as_deref(),
        PromptRenderer::terminal_width(),
        lock_indicator(&state.indicator).peer_spinner_glyph(),
    )
}

/// Draw the prompt block: in place on the live screen, or pinned at the bottom
/// of the scrolled screen while the overlay owns it. A line that starts with `/`
/// and has no space gets a live command suggestion.
pub(super) async fn render_prompt(
    overlay: &mut ScrollOverlay,
    renderer: &mut PromptRenderer,
    stdout: &mut std::io::Stdout,
    role: Role,
    prompt: &str,
    state: &Arc<ReplState>,
    input_state: &InputState,
) {
    let peer_lines = compose_peer_lines(&mut renderer.peer_reading, state, true);
    render_prompt_with_run(
        overlay,
        renderer,
        stdout,
        state,
        PromptRunParams {
            theme: &state.theme,
            role,
            prompt,
            input: input_state,
            peer_lines,
            run_row: None,
        },
    )
    .await;
}

/// The prompt's one drawing path, with the running turn's elapsed row as a
/// parameter: `None` on the live screen (the zone or the indicator owns that
/// row there) and on the scrolled screen with no turn tracked, `Some` on the
/// scrolled screen mid-turn — where the row stands directly above the prompt
/// span, exactly as the live screen composes it.
pub(super) async fn render_prompt_with_run(
    overlay: &mut ScrollOverlay,
    renderer: &mut PromptRenderer,
    stdout: &mut std::io::Stdout,
    state: &Arc<ReplState>,
    p: PromptRunParams<'_>,
) {
    let PromptRunParams {
        theme,
        role,
        prompt,
        input: input_state,
        peer_lines: peers,
        run_row,
    } = p;
    // The slash-command hint belongs to the input prompt; the approval prompt
    // takes a y/N answer and never has one.
    let sug = if matches!(role, Role::PromptSymbol) {
        current_suggestion(state, &input_state.line).await
    } else {
        None
    };
    // A line that starts with `!` will be run in the shell, not sent to the
    // model; the prompt says so while it is being typed.
    let role = if matches!(role, Role::PromptSymbol) {
        prompt_line_role(&input_state.line, state.shell.enabled)
    } else {
        role
    };
    // The subagent rows are shown on both screens: pinned beside the block on
    // the scrolled screen, rendered in the prompt block's tracked region on the
    // live screen.
    if overlay.is_active() {
        draw_scroll_overlay(
            overlay,
            stdout,
            renderer,
            theme,
            ScrollBottom {
                role,
                prompt,
                input: input_state,
                suggestion: sug.as_deref(),
                peer_lines: peers,
                run_row,
                text: overlay.view_active().then(|| SCROLLED_MARK.to_string()),
            },
        );
    } else {
        // The armed zone's composition is state-driven: while a turn runs the
        // clock block owns the screen's bottom rows and no prompt display
        // paints — the standing face is the running clock alone, and the beat
        // is the rows' only writer. The one armed face that still paints is
        // the tool-approval prompt (an input-possible state): its span
        // re-anchors the zone's floor and the beat composes the run display
        // above it, exactly as the shipped approval takeover did. The shipped
        // render below stands down while armed for the same cursor-relative
        // reason it always did.
        if zone_armed() {
            // The prompt span paints for every input-possible state: the
            // tool-approval prompt (as shipped) and now the typed-prompt
            // line while a turn runs (R7.1) — its span re-anchors the
            // zone's floor and the beat composes the run display above it.
            if matches!(role, Role::Confirm | Role::PromptSymbol) {
                zone_paint_span(theme, role, prompt, input_state, sug.as_deref());
            }
            return;
        }
        // The live prompt block takes the screen's bottom rows from here, and
        // the caret is parked *inside* it. The indicator's block is
        // cursor-relative (erase upward from the caret, repaint downward from
        // it), so painting here would land on the prompt — the elapsed row on
        // the prompt's own last row, which is the row the prompt alone owns. The
        // indicator stands down until a turn zone takes the rows and composes
        // the elapsed row above the span; `finish` still records the outcome
        // row, so nothing is lost from the transcript.
        lock_indicator(&state.indicator).set_prompt_owned(true);
        renderer.render(
            stdout,
            RenderParams {
                theme,
                role,
                prompt,
                input: input_state,
                suggestion: sug.as_deref(),
                peer_lines: &peers,
                run_row: None,
                marker: None,
            },
        );
    }
}

/// Redraw the scrolled screen from whatever the REPL is currently doing: the
/// prompt (or the approval prompt) when it waits for input, the running turn's
/// spinner row when it does not. `fresh_peers`: read the registry for the
/// subagent rows, as every redraw does but the beat at rest. The spinners are
/// drawn as they stand: the caller moves them ([`ScrollOverlay::step_spinners`]).
pub(super) async fn draw_scrolled(
    overlay: &mut ScrollOverlay,
    renderer: &mut PromptRenderer,
    stdout: &mut std::io::Stdout,
    state: &Arc<ReplState>,
    input_state: &InputState,
    fresh_peers: bool,
    awaiting_approval: bool,
) {
    // The block is suspended while the overlay owns the screen, so its face is
    // handed to the prompt pin as the row above the span. `overlay_status_row`
    // answers `None` when nothing is tracked, so the not-running prompt below
    // is the same arm as before.
    let run_row = lock_indicator(&state.indicator).overlay_status_row();
    let peer_lines = compose_peer_lines(&mut renderer.peer_reading, state, fresh_peers);
    let (role, prompt) = if awaiting_approval {
        (Role::Confirm, APPROVAL_PROMPT)
    } else {
        (Role::PromptSymbol, PROMPT)
    };
    render_prompt_with_run(
        overlay,
        renderer,
        stdout,
        state,
        PromptRunParams {
            theme: &state.theme,
            role,
            prompt,
            input: input_state,
            peer_lines,
            run_row,
        },
    )
    .await;
}
