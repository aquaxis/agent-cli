//! The raw-mode input loop. [`RawLoop`] holds what its `select!` arms share:
//! the arms that hear from the rest of the program have their methods here,
//! the terminal's events (keys, wheel, mouse) theirs in `raw_loop/events.rs`.

use super::*;

mod events;

/// Raw-mode input loop with crossterm. A dedicated pump thread
/// (`run_input_pump`) is the only consumer of crossterm's event reader:
/// it polls, drains and forwards events over a channel, and answers
/// cursor-position queries from the same thread, so concurrent users of
/// the single global reader that starve each other cannot exist by
/// construction.
pub(super) async fn run_input_loop_raw(state: Arc<ReplState>, channels: InputLoopChannels) {
    // Enable raw mode; guard restores on drop
    let _raw_guard = match RawModeGuard::enable() {
        Ok(g) => g,
        Err(e) => {
            tracing::error!(target: "agent_cli::app", "failed to enable raw mode: {e}");
            // Fall back to non-raw mode — but we can't do history navigation without raw mode.
            // Just proceed with line-oriented input using stdin.
            let stdin = tokio::io::stdin();
            run_input_loop_line(stdin, state, channels, true).await;
            return;
        }
    };
    let mut raw_loop = RawLoop::start(state, channels).await;
    raw_loop.run().await;
    raw_loop.finish().await;
    // `raw_loop` is dropped here, then _raw_guard: terminal mode restored
}

/// What the loop keeps between two events.
///
/// The fields are dropped from top to bottom when the loop ends or its task is
/// aborted: the receiving ends go before the work that is still running.
struct RawLoop {
    /// Asks the pump for the cursor position; `None` if it could not start.
    pump_query_tx: Option<std::sync::mpsc::Sender<CursorQuery>>,
    event_rx: mpsc::Receiver<CtEvent>,
    /// The wheel scrollback.
    overlay: ScrollOverlay,
    /// The last change of the window's size, for the idle band beat.
    resized: Option<std::time::Instant>,
    /// The reconcile clock: a turn the input loop did not submit — a peer prompt
    /// arriving over IPC, a queued prompt the agent dequeued on its own — runs
    /// with nobody holding the rows above the prompt. Its arm hands them
    /// to the turn zone the moment it sees the turn in flight, so the elapsed
    /// row is composed above the prompt in every state instead of being painted
    /// onto the prompt's own bottom row by the cursor-relative block. Low
    /// frequency: the loop only has to notice, never to race. At rest the same
    /// tick is the beat of the subagent rows.
    zone_timer: tokio::time::Interval,
    renderer: PromptRenderer,
    notice_rx: Option<mpsc::UnboundedReceiver<Notice>>,
    agent_idle_rx: mpsc::Receiver<()>,
    shutdown_rx: watch::Receiver<bool>,
    stdout: std::io::Stdout,
    /// Only with sub-agents: until when Enter is ignored because it was meant for
    /// a question that has just gone.
    enter_ignored_until: Option<std::time::Instant>,
    /// Only with sub-agents: a question that was taken from the channel as a key
    /// was pressed.
    held_question: Option<ApprovalRequest>,
    /// When the last key was pressed.
    last_key: Option<std::time::Instant>,
    /// `None` once the channel has closed.
    approval_rx: Option<mpsc::Receiver<ApprovalRequest>>,
    /// The typed prompt's buffer stowed while a tool-approval prompt owns the
    /// input line (R7.6): the mid-turn text the user typed is never dropped —
    /// it is stowed here and unstowed when the approval is answered.
    stowed_input: Option<InputState>,
    /// The task behind `agent_tx`; dropping the set ends it with the loop.
    _relay: tokio::task::JoinSet<()>,
    /// Everything the loop tells the agent goes through a relay. The agent
    /// reads its bounded channel between turns only, so a send on it could hold
    /// the loop — and with it every key — for the rest of a turn. One relay
    /// keeps the messages in order.
    agent_tx: mpsc::UnboundedSender<AgentInput>,
    /// The count of the turns submitted here.
    own_turns: OwnTurns,
    /// The lines submitted during a turn that wait for its end.
    queue: LineQueue,
    /// Commands that wait for another process (`/stop`, `/spawn`, `/send`). Each
    /// runs on its own task and its arm prints the report.
    jobs: tokio::task::JoinSet<Report>,
    /// Every `/send --ask` waiting for its peer's answer on a background task;
    /// its arm prints each outcome (answer or the disambiguated failure)
    /// as it arrives. A new ask joins the set: it never displaces one still
    /// pending, whose answer would otherwise be dropped with its receiver.
    pending_asks: crate::tools::send_to::PendingAsks,
    /// The `!` command currently running, if any. It is kept next to
    /// `prompt_state` rather than inside it so its `select!` arm can poll
    /// it while the other arms still read the state.
    shell_run: Option<crate::shell::ShellRun>,
    prompt_state: PromptState,
    input_state: InputState,
    /// The loop's synchronous turn-start listener.
    turn_in_flight_rx: Option<watch::Receiver<bool>>,
    shutdown_tx: watch::Sender<bool>,
    state: Arc<ReplState>,
}

impl RawLoop {
    /// Set the loop up and draw the first prompt.
    async fn start(state: Arc<ReplState>, channels: InputLoopChannels) -> Self {
        let InputLoopChannels {
            input_tx,
            shutdown_tx,
            shutdown_rx,
            agent_idle_rx,
            approval_rx,
            turn_in_flight_rx,
            notice_rx,
        } = channels;
        let (agent_tx, mut relay_rx) = mpsc::unbounded_channel::<AgentInput>();
        let mut relay = tokio::task::JoinSet::new();
        relay.spawn(async move {
            while let Some(input) = relay_rx.recv().await {
                if input_tx.send(input).await.is_err() {
                    break;
                }
            }
        });
        let mut zone_timer =
            tokio::time::interval(tokio::time::Duration::from_millis(ZONE_RECONCILE_MS));
        zone_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        zone_timer.tick().await; // consume the immediate first tick

        // The terminal has to report mouse events for the whole session, not
        // only while a turn runs, so the input loop owns reporting here (the
        // indicator's own switch is disabled in that case) and
        // `RawModeGuard::drop` turns it off exactly once, when raw mode ends.
        if state.scroll {
            let _ = std::io::stderr().execute(crossterm::event::EnableMouseCapture);
        }
        let (pump_query_tx, event_rx) = spawn_input_pump();

        let mut raw_loop = Self {
            pump_query_tx,
            event_rx,
            overlay: ScrollOverlay::new(),
            resized: None,
            zone_timer,
            renderer: PromptRenderer::new(),
            notice_rx,
            agent_idle_rx,
            shutdown_rx,
            stdout: std::io::stdout(),
            enter_ignored_until: None,
            held_question: None,
            last_key: None,
            approval_rx: Some(approval_rx),
            stowed_input: None,
            _relay: relay,
            agent_tx,
            own_turns: OwnTurns::default(),
            queue: LineQueue::default(),
            jobs: tokio::task::JoinSet::new(),
            pending_asks: crate::tools::send_to::PendingAsks::default(),
            shell_run: None,
            prompt_state: PromptState::Ready,
            input_state: InputState::new(),
            turn_in_flight_rx,
            shutdown_tx,
            state,
        };
        raw_loop.render_prompt().await;
        raw_loop
    }

    /// Serve the events until the session is to end.
    async fn run(&mut self) {
        loop {
            self.close_unasked_approval().await;
            if self.run_queued_lines().await == Flow::Exit {
                break;
            }

            // Read current history for navigation (deduplicated for smooth up/down browsing)
            let history_snapshot: Vec<String> = {
                let h = self.state.history.read().await;
                dedup_consecutive(&h)
            };

            // While a sub-agent's question is up nothing else is printed: a line in
            // between would part it from the request it refers to.
            let undisturbed =
                !(self.state.team.is_some() && self.prompt_state.is_awaiting_approval());
            let question_may_open = question_may_open(
                self.state.team.is_some(),
                self.last_key.map(|at| at.elapsed()),
                !self.event_rx.is_empty(),
            );

            // Key events are polled in all states (Ready, Pending, AwaitingApproval)
            // so the user can interrupt LLM execution with ESC or Ctrl-C.

            tokio::select! {
                biased;
                changed = self.shutdown_rx.changed() => {
                    if changed.is_err() || *self.shutdown_rx.borrow() {
                        break;
                    }
                }
                // The turn's synchronous arm: a `TurnStart` lands the same instant
                // the display task says so — no 150 ms window streams the turn's
                // leading deltas onto rows the zone has not taken yet. The running
                // flow's own states keep their spans (the approval's takeover arms
                // the zone the same way at its own hand-off).
                //
                // No select-level `if`: the arm's own condition is snapshotted
                // when the select enters, so a change the loop blocked on would
                // never wake a disabled branch — the same 150 ms window the
                // reconcile tick serves would stream the turn's leading deltas
                // onto the prompt's freshly returned rows. The method refines:
                // the sends follow the terminal's own edge (`TurnStart` results
                // in true, terminal in false), so a no-op send does not run the
                // arm either.
                _ = async {
                    match self.turn_in_flight_rx.as_mut() {
                        Some(rx) => rx.changed().await,
                        None => std::future::pending().await,
                    }
                } => self.on_turn_edge().await,
                // The turn terminal's prompt handoff: the notification is
                // consumed in every state, so the prompt the answer's display
                // completes onto is the shipped flow's own return, never the
                // reconcile timer's.
                res = self.agent_idle_rx.recv() => {
                    match res {
                        Some(()) => self.on_agent_idle().await,
                        None => break,
                    }
                }
                // Approval request arrived (only when not AwaitingApproval).
                req = async {
                    if let Some(held) = self.held_question.take() {
                        return Some(held);
                    }
                    match self.approval_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending::<Option<ApprovalRequest>>().await,
                    }
                }, if !self.prompt_state.is_awaiting_approval() && self.approval_rx.is_some() && question_may_open => {
                    self.on_approval_request(req).await;
                }
                // A command that ran off the loop has something to say. Like the
                // notices below it waits while the view is scrolled back.
                report = self.jobs.join_next(), if !self.jobs.is_empty() && !self.overlay.is_active() && undisturbed => {
                    if let Some(Ok(report)) = report {
                        self.on_report(report).await;
                    }
                }
                // A `/send --ask` said nothing still: its runner answers on its
                // own task, and this arm reports the outcome — the peer's answer
                // or the disambiguated failure — the moment it is known, without
                // holding the loop away from anything else you type meanwhile.
                (ask_peer, ask_outcome) = self.pending_asks.next(), if !self.pending_asks.is_empty() && undisturbed => {
                    self.on_ask_outcome(&ask_peer, ask_outcome).await;
                }
                // An out-of-band notice the agent emitted with no turn in flight
                // (a peer's report, a `/clear` confirmation), handed over by the
                // display task. Under the scrolled view the notice waits in the
                // channel until the live screen is back.
                notice = async {
                    match self.notice_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending::<Option<Notice>>().await,
                    }
                }, if self.notice_rx.is_some() && !self.overlay.is_active() && undisturbed => {
                    self.on_notice(notice).await;
                }
                // Receive a crossterm event from the pump — the session's single
                // reader thread — in all states (Ready, Pending, AwaitingApproval).
                // During Pending the line stays editable, Enter submits it (`route_submission`
                // decides what that means) and ESC / Ctrl-C cancel.
                ct_event = self.event_rx.recv() => {
                    // The pump is gone: its channels close when the session ends,
                    // the same condition that closes the loop here.
                    let Some(ct_event) = ct_event else {
                        break;
                    };
                    if self.on_events(ct_event, &history_snapshot).await == Flow::Exit {
                        break;
                    }
                }
                // The tick is the loop's only periodic wake with no events flowing.
                _ = self.zone_timer.tick() => self.on_tick(undisturbed).await,
                // A `!` command is running: print what it produces as it arrives,
                // so a long command shows progress and every line lands in the
                // scrollback like any other output. The last arm on purpose: the
                // select is biased, and a command that prints without a pause must
                // not keep the keys above from being read.
                produced = async {
                    match self.shell_run.as_mut() {
                        Some(run) => run.next().await,
                        None => std::future::pending::<Option<crate::shell::ShellLine>>().await,
                    }
                }, if self.shell_run.is_some() && undisturbed => {
                    self.on_shell_output(produced).await;
                }
            }
        }
    }

    /// The two halves of the loop's state as the submit steps take them, and
    /// the queue beside them.
    fn parts(&mut self) -> (PromptView<'_>, LoopWork<'_>, &mut LineQueue) {
        let view = PromptView {
            overlay: &mut self.overlay,
            renderer: &mut self.renderer,
            stdout: &mut self.stdout,
            state: &self.state,
            input: &self.input_state,
        };
        let work = LoopWork {
            prompt_state: &mut self.prompt_state,
            shell_run: &mut self.shell_run,
            pending_asks: &mut self.pending_asks,
            jobs: &mut self.jobs,
            own_turns: &mut self.own_turns,
            agent_tx: &self.agent_tx,
            agent_idle_rx: &mut self.agent_idle_rx,
        };
        (view, work, &mut self.queue)
    }

    fn view(&mut self) -> PromptView<'_> {
        self.parts().0
    }

    /// Draw the prompt the state asks for: the approval's, or the typed line's.
    async fn render_prompt(&mut self) {
        let (role, prompt) = self.prompt_state.prompt();
        render_prompt(
            &mut self.overlay,
            &mut self.renderer,
            &mut self.stdout,
            role,
            prompt,
            &self.state,
            &self.input_state,
        )
        .await;
    }

    async fn draw_scrolled(&mut self, fresh_peers: bool) {
        draw_scrolled(
            &mut self.overlay,
            &mut self.renderer,
            &mut self.stdout,
            &self.state,
            &self.input_state,
            fresh_peers,
            self.prompt_state.is_awaiting_approval(),
        )
        .await;
    }

    /// Whether the scrolled screen is due for a redraw.
    fn scrolled_needs_refresh(&self) -> bool {
        self.overlay
            .needs_refresh(self.prompt_state.is_pending(), self.renderer.peer_rows > 0)
    }

    /// The agent stopped waiting for the answer to an approval (the turn was
    /// cancelled, or the sub-agent that asked is gone): the question leaves the
    /// screen and the typed line returns.
    async fn close_unasked_approval(&mut self) {
        if !self.prompt_state.approval_withdrawn() {
            return;
        }
        self.prompt_state = if self.state.team.is_some() {
            self.enter_ignored_until = Some(std::time::Instant::now() + KEY_QUIET);
            resting_state(self.shell_run.is_some())
        } else {
            PromptState::Pending
        };
        zone_span_retire();
        self.input_state = self.stowed_input.take().unwrap_or_default();
        if !self.overlay.is_active() {
            self.renderer.clear_block(&mut self.stdout, false);
            self.renderer.reset();
        }
        lock_indicator(&self.state.indicator).resume();
        if self.state.team.is_some() {
            let line = "[info] approval request withdrawn";
            raw_eprintln(true, &self.state.theme.err(Role::Info, line));
        }
        if !self.prompt_state.is_shell() {
            self.view().paint().await;
        }
    }

    /// The queue's turn: whenever the prompt is free — a turn or a `!`
    /// command ended, or a queued line turned out to start no turn — the
    /// next line takes the path a typed one takes. Under the scrolled view
    /// the echo needs a zone to record it for the live screen.
    async fn run_queued_lines(&mut self) -> Flow {
        while self.prompt_state.is_ready()
            && !turn_holds_the_order(&self.state)
            && (!self.overlay.is_active() || zone_armed())
        {
            let Some(line) = self.queue.pop() else {
                break;
            };
            let (view, work, _) = self.parts();
            if submit_line(view, work, &line, false).await == Flow::Exit {
                return Flow::Exit;
            }
        }
        Flow::Stay
    }

    /// The display task saw a turn start or end.
    async fn on_turn_edge(&mut self) {
        let started = self.turn_in_flight_rx.as_ref().map(|rx| *rx.borrow());
        if !started.unwrap_or(false) {
            // The terminal's edge. The idle arm owns the hand-off of
            // the turn the prompt waits for; a turn it does not wait
            // for — another agent's, or a cancelled one, which sends no
            // idle notification — gives the rows back here.
            if zone_armed()
                && !self.state.turn_in_flight.load(Ordering::SeqCst)
                && (self.prompt_state.is_ready() || self.prompt_state.is_shell())
            {
                self.give_rows_back().await;
            }
        } else if self.state.turn_in_flight.load(Ordering::SeqCst)
            && !self.prompt_state.is_pending()
            && !zone_armed()
        {
            self.arm_zone();
        }
    }

    /// The turn is over: the zone gives the screen back — its rows erased, the
    /// record's tail replayed above the fresh prompt — before the shipped render.
    async fn give_rows_back(&mut self) {
        let ready = self.prompt_state.is_ready();
        self.view().after_turn(ready).await;
    }

    /// Hand the rows above the prompt to a turn this loop did not submit.
    ///
    /// The arm is spanless: the running turn's bottom line is the clock alone.
    /// The one span that still paints is the tool-approval prompt — an
    /// input-possible state whose span re-anchors the zone's floor and keeps
    /// its shipped takeover.
    fn arm_zone(&self) {
        zone_arm(&self.state);
        if self.prompt_state.is_awaiting_approval() {
            zone_paint_span(
                &self.state.theme,
                Role::Confirm,
                APPROVAL_PROMPT,
                &self.input_state,
                None,
            );
        }
    }

    /// A turn has ended. Pending: the typed path's handoff, as shipped. Ready
    /// with no turn in flight: a turn this loop did not submit (peer/serve)
    /// ended — the same handoff, so the prompt returns between back-to-back
    /// turns instead of racing the next TurnStart against the 150 ms tick.
    /// AwaitingApproval or a turn already in flight: the running flow's own
    /// rows (the approval span and the next turn keep the zone); the mark is
    /// dropped quietly, the same quietness the click pass serves.
    async fn on_agent_idle(&mut self) {
        // The turn can end while its question is still up.
        self.close_unasked_approval().await;
        if self.prompt_state.is_pending() && !self.own_turns.all_ended(&self.state.turns) {
            // Another agent's turn ended; the one submitted here is still to
            // come, so the wait goes on.
        } else if self.prompt_state.is_pending() {
            self.prompt_state = resting_state(self.shell_run.is_some());
            self.give_rows_back().await;
        } else if self.prompt_state.is_awaiting_approval()
            || self.state.turn_in_flight.load(Ordering::SeqCst)
        {
            // The running flow's own: the approval the user answers and the
            // turn that started keep the screen; the notification is not the
            // handoff.
        } else {
            // The loop sat ready while the turn ran (a peer/serve prompt): the
            // turn ended, so the prompt returns the same way the typed path
            // returns it — unless the reconcile tick had handed the rows back
            // earlier (its own disarm fired first), whose paint this one would
            // only duplicate a row above the fresh prompt.
            if zone_armed() {
                self.give_rows_back().await;
            }
        }
    }

    async fn on_approval_request(&mut self, req: Option<ApprovalRequest>) {
        match req {
            // The turn that asked has been cancelled meanwhile: there is nobody
            // left to answer.
            Some(req) if req.response.is_closed() => {}
            // A key came at the same moment: it was meant for the prompt, and
            // goes there first.
            Some(req) if self.state.team.is_some() && !self.event_rx.is_empty() => {
                self.held_question = Some(req);
            }
            // `/auto on` came while the question waited for its turn.
            Some(req)
                if self.state.team.is_some() && self.state.auto_approve.load(Ordering::SeqCst) =>
            {
                let _ = req.response.send(Verdict::Yes);
                if self.state.show_tool_calls {
                    let asker = req.asker.unwrap_or_default();
                    let line = approved_call_line(&asker, &req.tool_name, &req.args);
                    self.view().notice(Role::Info, &line).await;
                }
            }
            Some(req) => self.ask_for_approval(req).await,
            None => self.approval_rx = None,
        }
    }

    /// Print the request and give the input line to its question.
    async fn ask_for_approval(&mut self, req: ApprovalRequest) {
        // An approval needs an answer, so the scrolled view gives the screen
        // back before the request is printed.
        if self.overlay.is_active() {
            self.overlay.leave(&mut self.stdout);
            self.renderer.reset();
        }
        // Clear the current (possibly wrapped) prompt block, then print
        // the approval request on a fresh line. The indicator is
        // suspended for as long as the approval prompt owns the
        // bottom of the screen.
        lock_indicator(&self.state.indicator).suspend();
        self.renderer.clear_block(&mut self.stdout, false);
        let theme = &self.state.theme;
        raw_println(true, &theme.out(Role::Confirm, &approval_text(&req)));
        if let Some(line) =
            long_request_line(&req, PromptRenderer::terminal_width(), terminal_height())
        {
            raw_println(true, &theme.out(Role::Confirm, &line));
        }
        self.renderer.reset();
        // The typed prompt's buffer is not ours to drop (R7.6): stow it before
        // the y/N prompt takes the input line — the approval renders the y/N
        // answer on a fresh line — and the stowed buffer comes back the moment
        // the approval is answered, whatever the answer was.
        self.stowed_input = Some(std::mem::take(&mut self.input_state));
        self.prompt_state = PromptState::AwaitingApproval(req.response);
        self.render_prompt().await;
    }

    async fn on_report(&mut self, report: Report) {
        let hold = self.renderer.surrender(&mut self.stdout);
        report.print(true);
        if self.prompt_state.is_ready() || self.prompt_state.is_awaiting_approval() {
            self.renderer.reset_holding(hold);
            self.render_prompt().await;
        }
    }

    async fn on_ask_outcome(
        &mut self,
        ask_peer: &str,
        ask_outcome: Option<std::result::Result<String, String>>,
    ) {
        // The outcome prints above the prompt block, never from the idle
        // prompt's caret: clear the block (the peers' band included) first, or
        // its rows are stranded above the line. The surrender's hold keeps the
        // prompt on its row below it.
        let hold = self.renderer.surrender(&mut self.stdout);
        let theme = &self.state.theme;
        match ask_outcome {
            Some(Ok(text)) => {
                let line = format!("[peer reply] {ask_peer}: {text}");
                raw_println(true, &theme.out(Role::Info, &line));
            }
            Some(Err(why)) => {
                let line = format!("[send] {ask_peer}: {why}");
                raw_eprintln(true, &theme.err(Role::Failure, &line));
            }
            // The runner is gone with nothing to say (its receiver was dropped
            // with the loop): treat it as the end of that ask. `next` already
            // took the finished ask out of the set.
            None => {}
        }
        if !self.prompt_state.is_pending() {
            self.renderer.reset_holding(hold);
            self.render_prompt().await;
        }
    }

    /// The block is cleared (band, prompt, hint), the line prints where the
    /// prompt stood, and the prompt — the typed line and its cursor — repaints
    /// below it. The armed zone owns the screen, so there the line is only
    /// recorded, as before.
    async fn on_notice(&mut self, notice: Option<Notice>) {
        match notice {
            Some(notice) if zone_armed() => notice.print(true),
            Some(notice) => {
                // The surrender's hold keeps the prompt on its row: freed rows
                // the line does not refill become spare.
                let hold = self.renderer.surrender(&mut self.stdout);
                notice.print(true);
                if self.prompt_state.is_ready() || self.prompt_state.is_awaiting_approval() {
                    self.renderer.reset_holding(hold);
                    self.render_prompt().await;
                }
            }
            None => self.notice_rx = None,
        }
    }

    /// The reconcile arm: a turn the input loop did not submit — a peer
    /// prompt over IPC, a queued prompt the agent dequeued by itself —
    /// runs with nobody holding the rows above the prompt. Left alone
    /// the block's cursor-relative repaint lands on the prompt and the
    /// elapsed row takes the prompt's own bottom row. Handing the rows
    /// to the zone the moment the turn is seen composes the elapsed row
    /// above the prompt in every state. While the overlay owns the
    /// screen the same tick serves the scrolled view's beat instead:
    /// the tick is the loop's only periodic wake with no events flowing,
    /// so without it the pin's elapsed row would freeze (R6.6) —
    /// `needs_refresh` answers yes on every tick while subagent rows are
    /// shown or a turn runs, and on the 1 s repair beat otherwise (R6.5).
    async fn on_tick(&mut self, undisturbed: bool) {
        if self.overlay.is_active() {
            if self.scrolled_needs_refresh() {
                self.overlay
                    .step_spinners(&mut lock_indicator(&self.state.indicator), true);
                self.draw_scrolled(self.prompt_state.is_pending()).await;
            }
        } else if self.state.turn_in_flight.load(Ordering::SeqCst) {
            if !zone_armed() {
                self.arm_zone();
            }
        } else if zone_armed() && self.prompt_state.is_ready() {
            // The other half of the same handoff: that turn reached its
            // terminal event with no submit site of this loop to disarm
            // for it, so the zone is still standing over a prompt the
            // loop believes is idle. Give the rows back the way the
            // release arm does — the disarm's replay, a fresh renderer
            // and the prompt underneath.
            self.give_rows_back().await;
        } else if self.resized.is_some_and(|at| at.elapsed() < RESIZE_SETTLES) {
            // Nothing is painted before the window has settled.
        } else if self.prompt_state.is_ready() || !undisturbed {
            // At rest (the guards above own every other state: the
            // overlay refreshes its screen on its own beat, a turn's
            // arm/ownership is the branch above, and an armed zone has
            // just handed its rows back): the peers' band above the
            // prompt is the one thing that still changes — a child
            // reports a new tool, a new child spawns, a child exits and
            // its reaped row must go, and the elapsed face advances —
            // but no shipped painter recomposes it. Every tick composes
            // the band's face with the spinner's next frame and, when it
            // differs from the face last painted (the renderer's own
            // cache, kept beside its bookkeeping — the truth on
            // screen), the shipped paint redraws the band. With rows it
            // always differs, so the spinners move on every tick; an
            // empty-to-empty comparison repaints nothing, so a session
            // with no peers only pays for the registry reading, about
            // once a second. The paint goes through the shipped path
            // (prompt block only, the peers riding the tracked region),
            // so the band stays display-only and never enters the
            // transcript.
            if let Some(peer_lines) = idle_peer_beat(
                &mut self.renderer.peer_reading,
                &self.state,
                &self.renderer.peer_face,
            ) {
                // Repaint in place — no renderer reset here. The band is part
                // of the renderer's tracked region (`peer_rows` above the
                // prompt, `cursor_row`, `spare_rows`, the hint), and that
                // bookkeeping is what lets `render`'s erase climb to the top of
                // the old band and clear it before the fresh face paints. The
                // handoff arms reset because output has just moved the cursor
                // to a fresh line; at rest nothing has, so a reset would make
                // the erase cover the prompt row only and every beat would
                // stack a new copy of the band below the old one. A shrinking
                // or emptied band is anchored by `hint_anchor` (the prompt
                // keeps its row), and `render` re-records the face into
                // `peer_face`, so the next beat compares against the truth on
                // screen. The step is noted for the scrolled screen, so that
                // opening it does not add one.
                self.overlay.last_beat = std::time::Instant::now();
                // With sub-agents the rows also move over a question.
                let (role, prompt) = self.prompt_state.prompt();
                render_prompt_with_run(
                    &mut self.overlay,
                    &mut self.renderer,
                    &mut self.stdout,
                    &self.state,
                    PromptRunParams {
                        theme: &self.state.theme,
                        role,
                        prompt,
                        input: &self.input_state,
                        peer_lines,
                        run_row: None,
                    },
                )
                .await;
            }
        }
    }

    /// What the running `!` command produced.
    async fn on_shell_output(&mut self, produced: Option<crate::shell::ShellLine>) {
        use crate::shell::ShellLine;
        match produced {
            // The command's own output is printed unstyled: it is not
            // agent-cli's text to colour.
            Some(ShellLine::Out(l)) => raw_println(true, &l),
            Some(ShellLine::Err(l)) => raw_eprintln(true, &l),
            Some(ShellLine::End(status)) => {
                let run = self.shell_run.take().expect("a run was in progress");
                // For a cancelled one the cancel path has said so already.
                print_shell_status(&status, &self.state.theme, true);
                if let Some(context) = shell_context(run.finish(status), &self.state) {
                    let _ = self.agent_tx.send(context);
                }
                self.leave_shell_state().await;
            }
            // The runner ended without a terminal line (its task was dropped):
            // give the prompt back rather than hanging.
            None => {
                self.shell_run = None;
                self.leave_shell_state().await;
            }
        }
    }

    /// The command is over. Beside a turn, or while an approval is asked for, the
    /// state is theirs; only the shell state is ours to leave.
    async fn leave_shell_state(&mut self) {
        if self.prompt_state.is_shell() {
            self.prompt_state = PromptState::Ready;
            self.renderer.reset();
            self.view().paint().await;
        }
    }

    /// The end of the session as the loop sees it: what still runs is stopped,
    /// what still has to be said is printed, and the screen is put in order.
    async fn finish(&mut self) {
        // When exiting AwaitingApproval via the shutdown route, send false (deny) to the
        // agent's oneshot::Receiver to avoid leaving it dangling.
        if let PromptState::AwaitingApproval(resp_tx) =
            std::mem::replace(&mut self.prompt_state, PromptState::Ready)
        {
            let _ = resp_tx.send(Verdict::No);
        }
        // A `!` command still running when the REPL exits is stopped here rather
        // than orphaned: the runner kills the whole job, and we wait briefly for it
        // to confirm before the process goes away.
        if let Some(mut run) = self.shell_run.take() {
            run.cancel();
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                while let Some(line) = run.next().await {
                    if matches!(line, crate::shell::ShellLine::End(_)) {
                        break;
                    }
                }
            })
            .await;
        }
        // `/stop kid` followed by `/quit`: a command still waiting gets a moment to
        // reach the other process and report.
        let mut reports = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(done) = self.jobs.join_next().await {
                reports.extend(done.ok());
            }
        })
        .await;
        // Give the live screen back before tearing the prompt down, so the session
        // never ends on the alternate screen. The zone — still armed when the last
        // turn is drained under a shutdown — lets go first, so the leave writes on
        // a screen no other painter holds.
        zone_disarm();
        self.overlay.leave(&mut self.stdout);
        // Ensure the prompt block (possibly wrapped) is cleaned up before exit
        lock_indicator(&self.state.indicator).suspend();
        self.renderer.clear_block(&mut self.stdout, false);
        for report in &reports {
            report.print(true);
        }
        // What has not been shown yet. The channel is closed first: a notice that
        // comes later is printed by its sender.
        if let Some(mut waiting) = self.notice_rx.take() {
            waiting.close();
            while let Ok(notice) = waiting.try_recv() {
                notice.print(true);
            }
        }
        let _ = self.shutdown_tx.send(true);
    }
}
