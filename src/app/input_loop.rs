//! What both forms of the input loop share: the prompt's state, its channels and
//! the choice between them. With a terminal it is the loop of `raw_loop.rs`,
//! which owns the prompt, otherwise the line-oriented one of `line_loop.rs`.

use super::*;

/// Input loop state.
///
/// - `Ready`: Render prompt and read from stdin.
/// - `Pending`: Waiting for AI response to the previous user input; the raw loop keeps the line
///   editable and `Enter` working (see `submit.rs`), the line loop stops reading stdin.
/// - `AwaitingApproval(resp_tx)`: Agent is requesting tool execution approval.
///   The next stdin line is interpreted as y/N and returned to the agent via `resp_tx`.
pub(super) enum PromptState {
    Ready,
    Pending,
    AwaitingApproval(oneshot::Sender<Verdict>),
    /// A `!<command>` typed at the prompt is running: its output is streaming,
    /// `Esc` cancels it, and the prompt is not accepting a line. The agent is
    /// not involved — nothing was sent to it and nothing is waited on. The run
    /// itself lives next to this state, so the loop can poll it and the other
    /// branches can still look at the state. A command running beside a turn
    /// leaves the state to the turn; this one follows if the turn ends first.
    Shell,
}

impl PromptState {
    /// An approval is on screen that nobody waits for any more.
    pub(super) fn approval_withdrawn(&self) -> bool {
        matches!(self, PromptState::AwaitingApproval(answer) if answer.is_closed())
    }

    pub(super) fn is_ready(&self) -> bool {
        matches!(self, PromptState::Ready)
    }
    pub(super) fn is_pending(&self) -> bool {
        matches!(self, PromptState::Pending)
    }
    pub(super) fn is_awaiting_approval(&self) -> bool {
        matches!(self, PromptState::AwaitingApproval(_))
    }
    pub(super) fn is_shell(&self) -> bool {
        matches!(self, PromptState::Shell)
    }

    /// Answer an open approval with "no" as the loop ends, so that the agent's
    /// `oneshot::Receiver` is not left dangling.
    pub(super) fn deny_open_approval(&mut self) {
        if let PromptState::AwaitingApproval(resp_tx) = std::mem::replace(self, PromptState::Ready)
        {
            let _ = resp_tx.send(Verdict::No);
        }
    }

    /// The prompt that belongs to the state, and its colour.
    pub(super) fn prompt(&self) -> (Role, &'static str) {
        if self.is_awaiting_approval() {
            (Role::Confirm, APPROVAL_PROMPT)
        } else {
            (Role::PromptSymbol, PROMPT)
        }
    }
}

/// The next approval request; never, once the channel has been given up.
pub(super) async fn next_approval_request(
    approval_rx: &mut Option<mpsc::Receiver<ApprovalRequest>>,
) -> Option<ApprovalRequest> {
    match approval_rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// RAII guard that enables crossterm raw mode on creation and disables it on drop.
/// Ensures the terminal is restored even on panic or early return.
pub(super) struct RawModeGuard;

impl RawModeGuard {
    pub(super) fn enable() -> std::io::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

/// Whether the raw input loop will be able to run.
pub(super) fn raw_mode_works() -> bool {
    RawModeGuard::enable().is_ok()
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        // The progress indicator turns mouse reporting on for the duration of a
        // turn; make sure it can never outlive the raw-mode session.
        let _ = std::io::stderr().execute(crossterm::event::DisableMouseCapture);
        let _ = terminal::disable_raw_mode();
    }
}

/// Whether a click at absolute row `row` lands on the progress indicator's
/// block, and not on the elapsed display's own row. While a turn runs the
/// indicator is the last writer, so the cursor stands on the block's final row
/// and the block covers `painted_rows` rows ending there — but the block's
/// first row is the spinner-and-elapsed row itself, which the click rule does
/// not target: toggling the thinking view is for the reasoning rows alone, so
/// a one-row block (the spinner alone) is never a hit and the span is strict
/// at the top. Pure so it can be unit-tested without a terminal. (The
/// rule in `zone.rs` differs: the status row is the block's LAST row there,
/// and the exclusion pivots to it.)
pub(super) fn click_hits_indicator(painted_rows: u16, cursor_row: u16, row: u16) -> bool {
    if painted_rows <= 1 {
        return false;
    }
    let top = cursor_row.saturating_sub(painted_rows - 1);
    row > top && row <= cursor_row
}

/// How long no key may have been pressed before a sub-agent's question takes
/// the input line. It can come while the user types, and the rest of his line
/// must not answer it.
pub(super) const KEY_QUIET: Duration = Duration::from_millis(700);

/// Whether a tool approval may take the input line now. An agent in this
/// process asks only while the user waits for it, so its question always may.
pub(super) fn question_may_open(
    two_level: bool,
    last_key: Option<Duration>,
    keys_waiting: bool,
) -> bool {
    !two_level || (!keys_waiting && last_key.is_none_or(|ago| ago >= KEY_QUIET))
}

/// The REPL's input prompt, and the prompt that asks for a tool approval.
pub(super) const PROMPT: &str = "> ";

pub(super) const APPROVAL_PROMPT: &str = "approve? [y/N]: ";

/// The input loop's reconcile tick. The subagent rows are redrawn on each one
/// while there are any, so it is also the time between two of their spinner's
/// frames: at most 200 ms.
pub(super) const ZONE_RECONCILE_MS: u64 = 150;

/// How long the idle band beat pauses once the window has changed its size.
/// tmux folds its lines at once but passes a second change on only 250 ms
/// after the first, so until then a repaint may count rows the screen no
/// longer has and erase log lines above them.
pub(super) const RESIZE_SETTLES: Duration = Duration::from_millis(300);

/// Whether the idle peers' band repaints this beat: the freshly composed face
/// differs from the last painted one.
///
/// `cache` is the face the screen carries from the previous paint (kept beside
/// the renderer's bookkeeping, since the renderer is what erases the rows);
/// `fresh` is the composition now. An element-wise comparison, not an equality
/// shortcut: a turn string changing, a row added on spawn, a row lost on exit
/// and the elapsed face's own advance (which always moves while a child runs)
/// are all detected here. Two empty faces compare equal — a beat with no peers
/// at all composes and repaints nothing — while a face that lost its last row
/// (the cache's content composing to nothing) is a change: a row must be able
/// to disappear. Pure so the pin binds the decision without a terminal.
pub(super) fn should_repaint_idle_peers(cache: &[String], fresh: &[String]) -> bool {
    if cache.len() != fresh.len() {
        return true;
    }
    cache.iter().zip(fresh.iter()).any(|(old, new)| old != new)
}

/// One beat of the band above an idle prompt: the spinner's next frame, and the
/// face to paint when it differs from the `painted` one.
///
/// The clock moves before the compose, not after the paint: a key repaints the
/// prompt with the clock's frame, and a beat that composed that same frame
/// again would find nothing to paint and stand still.
pub(super) fn idle_peer_beat(
    reading: &mut PeerReading,
    state: &ReplState,
    painted: &[String],
) -> Option<Vec<String>> {
    lock_indicator(&state.indicator).peer_clock_advance();
    let fresh = compose_peer_lines(reading, state, false);
    should_repaint_idle_peers(painted, &fresh).then_some(fresh)
}

/// Check if stdin is a TTY (for deciding whether to enable raw mode).
pub(super) fn stdin_is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
}

/// The channels the input loop talks over: prompts out to the agent, the
/// shutdown pair, the agent's idle notifications, tool-approval requests and
/// (when a display task runs) the turn-in-flight watch.
pub(crate) struct InputLoopChannels {
    pub(crate) input_tx: mpsc::Sender<AgentInput>,
    pub(crate) shutdown_tx: watch::Sender<bool>,
    pub(crate) shutdown_rx: watch::Receiver<bool>,
    pub(crate) agent_idle_rx: mpsc::Receiver<()>,
    pub(crate) approval_rx: mpsc::Receiver<ApprovalRequest>,
    pub(crate) turn_in_flight_rx: Option<watch::Receiver<bool>>,
    /// Idle-time notices from the display task, printed by the raw loop above
    /// a repainted prompt. `None` everywhere the raw loop does not run.
    pub(crate) notice_rx: Option<mpsc::UnboundedReceiver<Notice>>,
}

/// Main loop that converts line input from stdin (or any `AsyncRead`) into `AgentInput`.
///
/// When `interactive` is `true` and stdin is a TTY, uses crossterm raw-mode input
/// with history navigation (up/down arrows) and line editing. When `interactive`
/// is `false` (tests, piped input), falls back to line-oriented
/// `BufReader::lines()` reading (original behaviour).
pub(crate) async fn run_input_loop<R>(
    reader: R,
    state: Arc<ReplState>,
    channels: InputLoopChannels,
    interactive: bool,
) where
    R: AsyncRead + Unpin,
{
    // Determine whether to use crossterm raw mode
    let use_raw_mode = interactive && stdin_is_tty();

    if use_raw_mode {
        run_input_loop_raw(state, channels).await;
    } else {
        run_input_loop_line(reader, state, channels, interactive).await;
    }
}
