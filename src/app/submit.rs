//! What a submitted line does, at rest and while a turn runs.
//!
//! The rules are pure functions and small state types at the top of the file;
//! below them are the steps the raw input loop takes to carry them out. Every
//! line that runs — typed at rest, typed during a turn, or taken off the queue
//! — goes through [`submit_line`].

use std::collections::VecDeque;

use tokio::task::JoinSet;

use super::*;

/// What a submitted line is, as far as a running turn is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LineClass {
    /// Nothing but blanks.
    Blank,
    /// `!<command>`: runs beside the turn, one at a time.
    Shell,
    /// Runs beside the turn: every built-in that leaves the conversation
    /// alone, and whatever only prints an error or a usage line.
    Now,
    /// Belongs to the conversation, so it waits for its place in the order: a
    /// prompt, a custom command, or a built-in that changes the conversation.
    Queue,
    /// `/cancel`.
    Cancel,
}

/// Sort a submitted line.
pub(super) fn classify_submission(
    line: &str,
    shell_enabled: bool,
    custom_names: &[String],
) -> LineClass {
    use crate::shell::Line;
    let rest = match crate::shell::classify_line(line, shell_enabled) {
        Line::Empty => return LineClass::Blank,
        Line::Shell(_) => return LineClass::Shell,
        Line::ShellUsage => return LineClass::Now,
        Line::Prompt(_) => return LineClass::Queue,
        Line::Command(rest) => rest,
    };
    match split_command(rest).0 {
        "clear" | "reset" | "reload-persona" => LineClass::Queue,
        "cancel" => LineClass::Cancel,
        cmd if BUILTIN_COMMANDS.contains(&cmd) => LineClass::Now,
        cmd => match match_custom(cmd, custom_names.iter().map(String::as_str)) {
            CustomMatch::Exact(_) | CustomMatch::Prefix(_) => LineClass::Queue,
            CustomMatch::Ambiguous(_) | CustomMatch::Unknown => LineClass::Now,
        },
    }
}

/// What `Enter` does with the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    /// Leave the line as it is.
    Ignore,
    Run,
    Queue,
    Cancel,
    /// A second `!` command while one runs: say so and keep the typed line.
    RefuseShell,
}

/// Decide it. `busy` means a turn runs or older lines still wait.
pub(super) fn route_submission(class: LineClass, busy: bool, shell_running: bool) -> Route {
    match class {
        LineClass::Shell if shell_running => Route::RefuseShell,
        _ if !busy => Route::Run,
        LineClass::Blank => Route::Ignore,
        LineClass::Shell | LineClass::Now => Route::Run,
        LineClass::Queue => Route::Queue,
        LineClass::Cancel => Route::Cancel,
    }
}

/// The lines waiting for the running turn to end, oldest first.
#[derive(Debug, Default)]
pub(super) struct LineQueue(VecDeque<String>);

impl LineQueue {
    pub(super) fn push(&mut self, line: String) {
        self.0.push_back(line);
    }

    pub(super) fn pop(&mut self) -> Option<String> {
        self.0.pop_front()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Forget every waiting line; the notice to print when there were any.
    pub(super) fn drop_all(&mut self) -> Option<String> {
        let count = self.0.len();
        self.0.clear();
        (count > 0).then(|| dropped_notice(count))
    }
}

pub(super) fn dropped_notice(count: usize) -> String {
    let lines = if count == 1 { "line" } else { "lines" };
    format!("[info] {count} queued {lines} dropped (still in the input history)")
}

/// What a cancel request stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CancelTarget {
    Shell,
    Turn,
    /// The `!` command is already stopping and no turn runs.
    Nothing,
}

/// `shell` is `None` with no `!` command running, else whether that command
/// has already been asked to stop. The command goes first; once it has been
/// asked, the next request is the turn's, however long the command takes.
pub(super) fn cancel_target(shell: Option<bool>, turn: bool) -> CancelTarget {
    match shell {
        Some(false) => CancelTarget::Shell,
        _ if turn => CancelTarget::Turn,
        _ => CancelTarget::Nothing,
    }
}

/// The state the prompt goes to when no turn holds it any more.
pub(super) fn resting_state(shell_running: bool) -> PromptState {
    if shell_running {
        PromptState::Shell
    } else {
        PromptState::Ready
    }
}

/// What the display task tells the input loop about turns, beyond the idle
/// notification: which one is still on screen, and how many of the turns
/// submitted here have ended.
#[derive(Debug, Default)]
pub(crate) struct TurnProgress {
    /// Number of the user's own turn on screen, 0 for none.
    own_open: AtomicUsize,
    peer_open: AtomicBool,
    own_ended: AtomicUsize,
}

impl TurnProgress {
    /// `own` is the turn's number, 0 for another agent's.
    pub(super) fn turn_started(&self, own: usize) {
        self.own_open.store(own, Ordering::SeqCst);
        self.peer_open.store(own == 0, Ordering::SeqCst);
    }

    /// The turn has ended and everything it printed is out.
    pub(super) fn turn_ended(&self, own: usize) {
        if own > 0 {
            self.own_ended.store(own, Ordering::SeqCst);
        }
        self.own_open.store(0, Ordering::SeqCst);
        self.peer_open.store(false, Ordering::SeqCst);
    }

    pub(super) fn peer_open(&self) -> bool {
        self.peer_open.load(Ordering::SeqCst)
    }

    /// Whether the user's own turn number `turn` has ended.
    pub(super) fn own_ended(&self, turn: usize) -> bool {
        self.own_ended.load(Ordering::SeqCst) >= turn
    }
}

/// The turns this loop has submitted. Its counterpart in [`TurnProgress`]
/// follows the ones that ended, cancelled ones included, so the end of another
/// agent's turn is never taken for the end of the user's.
#[derive(Debug, Default)]
pub(super) struct OwnTurns {
    submitted: usize,
}

impl OwnTurns {
    pub(super) fn submit(&mut self) {
        self.submitted += 1;
    }

    /// Number of the turn submitted last.
    pub(super) fn latest(&self) -> usize {
        self.submitted
    }

    pub(super) fn all_ended(&self, progress: &TurnProgress) -> bool {
        progress.own_ended(self.submitted)
    }
}

/// Whether a turn runs that still has to give the prompt back. A cancelled
/// turn does not count: the prompt was taken back from it already, and its end
/// is not announced.
pub(super) fn turn_holds_the_order(state: &ReplState) -> bool {
    let own = state.turns.own_open.load(Ordering::SeqCst);
    (own > 0 && !state.cancel.own_cancelled(own))
        || (state.turns.peer_open() && state.suppress.load(Ordering::SeqCst) == 0)
}

/// Whether a prompt is with the sub-agents, or waits for one.
pub(super) fn prompts_are_open(state: &ReplState) -> bool {
    state.team.as_ref().is_some_and(|t| t.open_prompts() > 0)
}

/// Cancel what the user sees as running: every turn submitted here so far,
/// whether the agent has begun it or not, and another agent's turn if that is
/// what is on the screen. Turns that come later are not touched.
pub(super) fn cancel_running(state: &ReplState, own_turns: &OwnTurns) {
    state.cancel.cancel_own(own_turns.latest());
    if state.turns.peer_open() {
        begin_cancel(&state.cancel, &state.suppress, &state.turn_in_flight);
    }
}

/// The screen half of the raw loop's state.
pub(super) struct PromptView<'a> {
    pub(super) overlay: &'a mut ScrollOverlay,
    pub(super) renderer: &'a mut PromptRenderer,
    pub(super) stdout: &'a mut std::io::Stdout,
    pub(super) state: &'a Arc<ReplState>,
    pub(super) input: &'a InputState,
}

impl PromptView<'_> {
    pub(super) async fn paint(&mut self) {
        render_prompt(
            self.overlay,
            self.renderer,
            self.stdout,
            Role::PromptSymbol,
            PROMPT,
            self.state,
            self.input,
        )
        .await;
    }

    /// A turn gave the screen back: the zone's rows go, the log's tail stands,
    /// and the prompt follows on a fresh line. Beside a `!` command that still
    /// runs (`ready` false) no prompt is drawn — its output takes the rows, and
    /// what was typed comes back when it ends.
    pub(super) async fn after_turn(&mut self, ready: bool) {
        zone_disarm();
        self.renderer.reset();
        if ready {
            self.paint().await;
        } else {
            self.renderer.clear_block(self.stdout, false);
        }
    }

    /// Print one line above the prompt.
    pub(super) async fn notice(&mut self, role: Role, line: &str) {
        let hold = self.renderer.surrender(self.stdout);
        raw_eprintln(true, &self.state.theme.err(role, line));
        self.renderer.reset_holding(hold);
        self.paint().await;
    }
}

/// The other half: what a submitted line can start.
pub(super) struct LoopWork<'a> {
    pub(super) prompt_state: &'a mut PromptState,
    pub(super) shell_run: &'a mut Option<crate::shell::ShellRun>,
    pub(super) pending_asks: &'a mut crate::tools::send_to::PendingAsks,
    pub(super) jobs: &'a mut JoinSet<Report>,
    pub(super) own_turns: &'a mut OwnTurns,
    pub(super) agent_tx: &'a mpsc::UnboundedSender<AgentInput>,
    pub(super) agent_idle_rx: &'a mut mpsc::Receiver<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Flow {
    Stay,
    /// The REPL is to end.
    Exit,
}

/// The queue's acknowledgement of a line, on one row.
pub(super) fn queued_notice(line: &str, width: usize) -> String {
    crate::editor::truncate_display(
        &crate::editor::flatten_one_line(&format!("[queued] {line}")),
        width.saturating_sub(1),
    )
}

/// Run a submitted line: echo it, dispatch it, repaint the prompt.
///
/// `record` is whether the line still has to go into the input history; a
/// queued one was recorded when it was submitted. While a turn runs this is
/// reached only by lines that start none, so the prompt state is left alone.
pub(super) async fn submit_line(
    mut view: PromptView<'_>,
    work: LoopWork<'_>,
    line: &str,
    record: bool,
) -> Flow {
    let state = view.state;
    let trimmed = line.trim();
    // Echo the submitted line, then move to next line. The echo's hold: what
    // the surrender freed above the prompt row net of the echo. A repaint with
    // no turn starting hands it to `reset_holding` so the prompt keeps its row.
    let echo_hold = view.renderer.finish_line(
        view.stdout,
        &state.theme,
        prompt_line_role(line, state.shell.enabled),
        PROMPT,
        line,
    );

    // Only a line typed here can be a shell command: a peer's prompt never
    // reaches this classification.
    match crate::shell::classify_line(trimmed, state.shell.enabled) {
        crate::shell::Line::Shell(cmd) => {
            if record {
                push_history(state, trimmed).await;
            }
            raw_println(true, &state.theme.out(Role::ToolName, &format!("$ {cmd}")));
            *work.shell_run = Some(crate::shell::ShellRun::spawn(cmd, &state.shell));
            if work.prompt_state.is_ready() {
                *work.prompt_state = PromptState::Shell;
            } else {
                // Beside a turn the prompt stays available.
                view.renderer.reset_holding(echo_hold);
                view.paint().await;
            }
        }
        crate::shell::Line::ShellUsage => {
            raw_eprintln(
                true,
                &state
                    .theme
                    .err(Role::Info, "usage: !<command>  (runs it in the shell)"),
            );
            view.renderer.reset_holding(echo_hold);
            view.paint().await;
        }
        // Blank line: just redraw prompt
        crate::shell::Line::Empty => {
            view.renderer.reset_holding(echo_hold);
            view.paint().await;
        }
        crate::shell::Line::Command(rest) => {
            // Discard idle notifications of turns nobody waited for. Before
            // the line is sent, so its own turn's cannot be among them.
            while work.agent_idle_rx.try_recv().is_ok() {}
            match run_repl_command(rest, work.agent_tx, state, true, record).await {
                CommandResult::Quit => return Flow::Exit,
                CommandResult::SubmittedPrompt => {
                    enter_turn(&mut view, work.prompt_state, work.own_turns, echo_hold).await;
                }
                CommandResult::Continue => {
                    // Redraw prompt after command
                    view.renderer.reset_holding(echo_hold);
                    view.paint().await;
                }
                // The ask and the background command run on their own tasks;
                // the loop's select arms print their outcomes when they
                // arrive. No turn starts, so the prompt (and the peers' band
                // that `finish_line` surrendered with it) repaints now, below
                // the echo — left to the idle beat, both would be gone
                // until the next tick, and without rows the prompt for good.
                CommandResult::SpawnedAsk(run) => {
                    work.pending_asks.push(run);
                    view.renderer.reset_holding(echo_hold);
                    view.paint().await;
                }
                CommandResult::Background(command) => {
                    work.jobs.spawn(command.0);
                    view.renderer.reset_holding(echo_hold);
                    view.paint().await;
                }
            }
        }
        crate::shell::Line::Prompt(text) => {
            // Save to history (persistent + in-memory, skip consecutive duplicates)
            if record {
                push_history(state, text).await;
            }
            // As above: before the send.
            while work.agent_idle_rx.try_recv().is_ok() {}
            if work
                .agent_tx
                .send(AgentInput::UserPrompt(text.to_string()))
                .is_err()
            {
                return Flow::Exit;
            }
            enter_turn(&mut view, work.prompt_state, work.own_turns, echo_hold).await;
        }
    }
    Flow::Stay
}

/// A turn has been submitted: wait for it, and hand the live screen to the
/// turn zone — the prompt re-paints as the pinned span below the beat's rows.
/// With sub-agents there is nothing to wait for: the prompt stays where it is.
async fn enter_turn(
    view: &mut PromptView<'_>,
    prompt_state: &mut PromptState,
    own_turns: &mut OwnTurns,
    echo_hold: Hold,
) {
    if let Some(team) = &view.state.team {
        team.prompt_sent();
        view.renderer.reset_holding(echo_hold);
        view.paint().await;
        return;
    }
    own_turns.submit();
    *prompt_state = PromptState::Pending;
    zone_arm(view.state);
    if view.overlay.is_active() {
        // A queued line can start its turn while the view is scrolled back:
        // the zone waits for the live screen like any other turn's.
        zone_hide();
    }
    view.paint().await;
}

/// Take the prompt back from the running turn without waiting for the agent to
/// unwind, and drop what was queued behind it.
///
/// The token is the whole signal: an `AgentInput::Cancel` would only be read
/// once the turn had already ended, and would then print over the fresh prompt.
pub(super) async fn cancel_turn(
    mut view: PromptView<'_>,
    prompt_state: &mut PromptState,
    queue: &mut LineQueue,
    own_turns: &OwnTurns,
    shell_running: bool,
) {
    let state = view.state;
    cancel_running(state, own_turns);
    // Nothing continues the line the cancelled answer was streaming.
    crate::scroll::close_line();
    // The zone hands the screen back first — its rows are erased and the
    // record's tail stands as the log — and the indicator gives up the bottom
    // rows, before anything prints there.
    zone_disarm();
    lock_indicator(&state.indicator).suspend();
    view.renderer.clear_block(view.stdout, false);
    raw_eprintln(
        true,
        &state.theme.err(Role::Info, "[info] cancelled by user"),
    );
    if let Some(dropped) = queue.drop_all() {
        raw_eprintln(true, &state.theme.err(Role::Info, &dropped));
    }
    *prompt_state = resting_state(shell_running);
    view.renderer.reset();
    if prompt_state.is_ready() {
        view.paint().await;
    }
}

/// `Esc` / `Ctrl-C` during a turn, and `/cancel`.
pub(super) async fn request_cancel(
    mut view: PromptView<'_>,
    prompt_state: &mut PromptState,
    queue: &mut LineQueue,
    own_turns: &OwnTurns,
    shell_run: Option<&crate::shell::ShellRun>,
) {
    match cancel_target(shell_run.map(|run| run.is_stopping()), true) {
        CancelTarget::Shell => {
            if let Some(run) = shell_run {
                run.cancel();
            }
            view.notice(
                Role::Info,
                "[info] shell command cancelled by user (once more to stop the turn)",
            )
            .await;
        }
        CancelTarget::Turn => {
            cancel_turn(view, prompt_state, queue, own_turns, shell_run.is_some()).await;
        }
        CancelTarget::Nothing => {}
    }
}

/// Book-keeping for a forced return to the prompt: raise the cancellation and,
/// when a turn is actually in flight, record that one more turn is now
/// draining. Returns the armed outstanding count.
///
/// The turn-in-flight guard is load-bearing: raising the token while the agent
/// is idle (no `TurnStart` seen yet, or its terminal event already passed)
/// would otherwise arm a counter no terminal event ever consumes, and the
/// next turn — a peer prompt's, specifically — would then be displayed as
/// nothing at all: every event, including the "[info] peer prompt received"
/// line and the terminal `Done`, dropped and the queue apparently frozen.
/// The `suppress == 0` guard covers a second `Esc`/`Ctrl-C` pressed while the
/// first cancellation is still draining: the turn emits exactly one terminal,
/// so a second increment would be left over for that same wrong turn.
pub(super) fn begin_cancel(
    cancel: &CancelToken,
    suppress: &AtomicUsize,
    turn_in_flight: &AtomicBool,
) -> usize {
    cancel.cancel();
    if turn_in_flight.load(Ordering::SeqCst) && suppress.load(Ordering::SeqCst) == 0 {
        suppress.fetch_add(1, Ordering::SeqCst) + 1
    } else {
        suppress.load(Ordering::SeqCst)
    }
}

/// `/cancel`'s raise, guarded: the token is raised only while a turn is
/// actually in flight. Raised while the agent is idle, the flag would sit
/// with no unwind to consume or clear it (the turn-entry reset only runs on
/// the next turn), stranding every later peer prompt in the skip branch
/// until a manual prompt unstuck the session.
pub(super) fn raise_cancel_if_turn_in_flight(
    cancel: &CancelToken,
    turn_in_flight: &AtomicBool,
) -> bool {
    if turn_in_flight.load(Ordering::SeqCst) {
        cancel.cancel();
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn customs() -> Vec<String> {
        ["review", "deploy", "deliver", "help"]
            .map(String::from)
            .to_vec()
    }

    fn class(line: &str) -> LineClass {
        classify_submission(line, true, &customs())
    }

    #[test]
    fn what_belongs_to_the_conversation_is_queued() {
        for line in [
            "explain this",
            "  explain this  ",
            "/clear",
            "/reset",
            "/reload-persona",
            // A custom command, by name and by a prefix only it has.
            "/review",
            "/review src/main.rs",
            "/rev src/main.rs",
        ] {
            assert_eq!(class(line), LineClass::Queue, "{line}");
        }
    }

    #[test]
    fn every_other_builtin_and_what_only_prints_runs_at_once() {
        for cmd in BUILTIN_COMMANDS {
            let expected = match *cmd {
                "clear" | "reset" | "reload-persona" => LineClass::Queue,
                "cancel" => LineClass::Cancel,
                _ => LineClass::Now,
            };
            assert_eq!(class(&format!("/{cmd}")), expected, "/{cmd}");
            assert_eq!(class(&format!("/{cmd} arg")), expected, "/{cmd} arg");
        }
        // Unknown, ambiguous (deploy / deliver), and a bare `!`.
        for line in ["/nope", "/de", "/", "!", "!  "] {
            assert_eq!(class(line), LineClass::Now, "{line}");
        }
    }

    #[test]
    fn a_bang_line_is_a_shell_command_only_while_the_shell_is_on() {
        assert_eq!(class("!ls"), LineClass::Shell);
        assert_eq!(
            classify_submission("!ls", false, &customs()),
            LineClass::Queue
        );
        assert_eq!(class("   "), LineClass::Blank);
    }

    #[test]
    fn a_busy_prompt_routes_each_class_its_own_way() {
        use LineClass::*;
        for (class, route) in [
            (Blank, Route::Ignore),
            (Shell, Route::Run),
            (Now, Route::Run),
            (Queue, Route::Queue),
            (Cancel, Route::Cancel),
        ] {
            assert_eq!(route_submission(class, true, false), route, "{class:?}");
            // At rest every line takes the one submit path.
            assert_eq!(route_submission(class, false, false), Route::Run);
        }
        // One `!` command at a time; nothing else minds it.
        assert_eq!(route_submission(Shell, true, true), Route::RefuseShell);
        assert_eq!(route_submission(Now, true, true), Route::Run);
        assert_eq!(route_submission(Queue, true, true), Route::Queue);
    }

    #[test]
    fn the_queue_keeps_the_order_and_counts_what_it_drops() {
        let mut q = LineQueue::default();
        assert!(q.is_empty());
        assert_eq!(q.drop_all(), None, "nothing dropped, nothing said");
        for l in ["one", "/clear", "two"] {
            q.push(l.to_string());
        }
        assert_eq!(q.pop().as_deref(), Some("one"));
        assert_eq!(q.pop().as_deref(), Some("/clear"));
        assert_eq!(
            q.drop_all().as_deref(),
            Some("[info] 1 queued line dropped (still in the input history)")
        );
        assert!(q.is_empty());
        q.push("a".into());
        q.push("b".into());
        assert!(q.drop_all().unwrap().contains("2 queued lines dropped"));
    }

    #[test]
    fn the_first_cancel_stops_the_shell_command_and_the_next_the_turn() {
        assert_eq!(cancel_target(Some(false), true), CancelTarget::Shell);
        // Asked already, not finished yet: the turn is next all the same.
        assert_eq!(cancel_target(Some(true), true), CancelTarget::Turn);
        assert_eq!(cancel_target(None, true), CancelTarget::Turn);
        assert_eq!(cancel_target(Some(false), false), CancelTarget::Shell);
        assert_eq!(cancel_target(Some(true), false), CancelTarget::Nothing);
        assert_eq!(cancel_target(None, false), CancelTarget::Nothing);
    }

    #[test]
    fn a_turn_that_ends_beside_a_shell_command_leaves_the_prompt_to_it() {
        assert!(resting_state(true).is_shell());
        assert!(resting_state(false).is_ready());
    }

    #[test]
    fn only_the_end_of_the_submitted_turn_releases_it() {
        let progress = TurnProgress::default();
        let mut own = OwnTurns::default();
        // An approval of another agent's turn: nothing was submitted, so that
        // turn's end is what the prompt waits for.
        assert!(own.all_ended(&progress));

        own.submit();
        progress.turn_started(0);
        assert!(progress.peer_open());
        progress.turn_ended(0);
        assert!(!progress.peer_open());
        assert!(!own.all_ended(&progress), "a peer's turn ended, not ours");
        progress.turn_started(1);
        assert!(!progress.peer_open());
        progress.turn_ended(1);
        assert!(own.all_ended(&progress));

        // A cancelled turn still ends: its end does not release the next one.
        own.submit();
        own.submit();
        progress.turn_ended(2);
        assert!(!own.all_ended(&progress));
        progress.turn_ended(3);
        assert!(own.all_ended(&progress));
    }

    #[test]
    fn the_queued_notice_stays_on_one_row() {
        assert_eq!(queued_notice("next question", 80), "[queued] next question");
        let long = queued_notice(&"word ".repeat(50), 40);
        assert!(crate::editor::str_display_width(&long) < 40, "{long}");
        assert!(long.starts_with("[queued] word"));
    }
}
