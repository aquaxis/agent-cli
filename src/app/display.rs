//! The display task: it consumes the agent's events, prints them, drives the
//! progress indicator and tells the input loop when a turn is over.

use super::*;

/// What `run_display_task` runs on: the agent's event stream, the idle
/// notification back to the input loop, the shared indicator / suppression /
/// turn-flag state, and the display settings.
pub(super) struct DisplayTaskArgs {
    pub(super) event_rx: mpsc::Receiver<AgentEvent>,
    pub(super) agent_idle_tx: mpsc::Sender<()>,
    pub(super) display_indicator: Arc<std::sync::Mutex<StatusIndicator>>,
    pub(super) display_suppress: Arc<AtomicUsize>,
    pub(super) display_turn_flag: Arc<AtomicBool>,
    pub(super) turns: Arc<TurnProgress>,
    pub(super) cancel: Arc<CancelToken>,
    pub(super) turn_in_flight_tx: watch::Sender<bool>,
    /// Where an idle-time notice goes instead of being printed here (see
    /// [`idle_notice_line`]); `None` when no raw input loop drains it.
    pub(super) notice_tx: Option<mpsc::UnboundedSender<Notice>>,
    pub(super) show_thinking: ShowThinkingMode,
    pub(super) theme: Theme,
    pub(super) progress_enabled: bool,
    pub(super) show_tool_results: bool,
    pub(super) has_tty: bool,
}

/// The interactive display loop, extracted from `run` (testable): consumes
/// agent events, paints them, and on an unsuppressed terminal releases the
/// input loop's Pending wait with the idle notification.
///
/// The terminal is `Done` and nothing else: the agent emits it exactly once
/// per turn, after an `Error` too, so a turn releases the prompt exactly once.
/// Counting `Error` as well released it twice for a failed turn, and the second
/// notification ended the wait for the next one.
///
/// The notification is BEST-EFFORT (`try_send`, never an awaited send):
/// peer-prompt turns run while the user sits at an idle prompt (nobody is
/// Pending), so every such terminal deposits a notification nobody receives.
/// After eight of them the 8-slot channel is full, and an awaited send would
/// park this task there. A parked display task stops draining `event_rx`; the
/// event channel then backs up (64 slots) and the agent parks mid-turn with
/// its remaining queue intact — acked peer prompts stop being dequeued until
/// a manually typed prompt happens to drain the idle channel at submit and
/// revive the pipeline. Dropping the ninth notification is the safe outcome:
/// a full channel already holds eight unwatched terminals, so no Pending
/// waiter can be waiting on it, and the submit-time drains clear the stale
/// ones.
pub(super) async fn run_display_task(args: DisplayTaskArgs) {
    let (mut event_rx, mut display) = Display::new(args);
    let mut ticker = tokio::time::interval(TICK_INTERVAL);
    // A tick missed while the task was busy must not produce a burst of
    // catch-up repaints.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            ev = event_rx.recv() => match ev {
                Some(ev) => display.on_event(ev),
                None => break,
            },
            _ = ticker.tick() => display.beat(),
        }
    }
}

/// What the display task keeps between two events. The channel whose end
/// releases the input loop is dropped last.
struct Display {
    notice_tx: Option<mpsc::UnboundedSender<Notice>>,
    turn_in_flight_tx: watch::Sender<bool>,
    cancel: Arc<CancelToken>,
    turns: Arc<TurnProgress>,
    turn_flag: Arc<AtomicBool>,
    suppress: Arc<AtomicUsize>,
    indicator: Arc<std::sync::Mutex<StatusIndicator>>,
    agent_idle_tx: mpsc::Sender<()>,
    show_thinking: ShowThinkingMode,
    state: DisplayState,
    /// Where the cursor stands after the last displayed event; the indicator
    /// may only paint from column 0 of a fresh row.
    at_line_start: bool,
    /// Whether the next turn answers another agent's prompt.
    peer_turn: bool,
    /// The user's own turns so far, and the number of the current turn: 0
    /// between turns and for another agent's. See `CancelToken`.
    own_started: usize,
    current_own: usize,
}

impl Display {
    fn new(args: DisplayTaskArgs) -> (mpsc::Receiver<AgentEvent>, Self) {
        let mut state = DisplayState::new(args.has_tty);
        // With the indicator drawing right beneath it, a tool call is described
        // on a single row instead of dumping its raw arguments.
        state.compact_output = args.progress_enabled;
        // With the indicator on, reasoning is shown live in its block rather
        // than streamed into the scrollback.
        state.capture_thinking =
            args.progress_enabled && args.show_thinking != ShowThinkingMode::Hidden;
        // The `[tool-call]`/`[tool-result]` lines print only while the key keeps
        // them on; when it is off the whole turn reduces to the streamed text and
        // the completion mark.
        state.show_tool_results = args.show_tool_results;
        state.theme = args.theme;
        let display = Self {
            notice_tx: args.notice_tx,
            turn_in_flight_tx: args.turn_in_flight_tx,
            cancel: args.cancel,
            turns: args.turns,
            turn_flag: args.display_turn_flag,
            suppress: args.display_suppress,
            indicator: args.display_indicator,
            agent_idle_tx: args.agent_idle_tx,
            show_thinking: args.show_thinking,
            state,
            at_line_start: true,
            peer_turn: false,
            own_started: 0,
            current_own: 0,
        };
        (args.event_rx, display)
    }

    /// The progress indicator's tick.
    fn beat(&self) {
        // The armed zone: the beat owns the rows above the input span
        // — the clock block (spinner + thinking) composes from the
        // indicator's own face, the peers' band rides with it, and the
        // tick's screen writes stay suppressed.
        if zone_armed() {
            // Under the scrolled view the spinner is that screen's to
            // move, on its own beat.
            let shown = zone_on_screen();
            let block = {
                let mut ind = lock_indicator(&self.indicator);
                if shown {
                    ind.zone_advance_frame();
                }
                ind.zone_block_rows()
            };
            zone_beat(&block);
            return;
        }
        lock_indicator(&self.indicator).tick();
    }

    fn on_event(&mut self, ev: AgentEvent) {
        if matches!(ev, AgentEvent::PeerTurn) {
            self.peer_turn = true;
            return;
        }
        let is_idle = matches!(ev, AgentEvent::Done);
        let (drop_event, notify_idle) = self.track_turn(&ev);
        if drop_event {
            self.discard(is_idle);
        } else {
            self.show(ev);
        }
        // Only now is the turn over for the input loop: a line it submits next
        // must not print among the turn's last ones.
        if is_idle {
            self.turns.turn_ended(std::mem::take(&mut self.current_own));
        }
        if notify_idle {
            let _ = self.agent_idle_tx.try_send(());
        }
        if is_idle {
            // Wakes the loop for the turns that send no notification too.
            let _ = self.turn_in_flight_tx.send(false);
        }
    }

    /// Follow the turns by their first and last events. Returns whether the
    /// event is dropped, and whether it is to send an idle notification.
    fn track_turn(&mut self, ev: &AgentEvent) -> (bool, bool) {
        let is_idle = matches!(ev, AgentEvent::Done);
        // The turn-in-flight flag the input loop's cancel sites read:
        // a normal turn occupies the agent exactly between its TurnStart
        // and its terminal event; on a suppressed (cancelled) tail the
        // consuming terminal clears the flag the same way.
        let turn_start = matches!(ev, AgentEvent::TurnStart);
        // The flag carries the TurnStart-to-terminal correspondence (a turn is
        // in flight between those edges, not merely on the edge): only the two
        // edges write it. Flipping it false on the first streamed delta would
        // make a running turn read as ended from that instant — the cancel
        // bookkeeping and the reconcile tick would both see a turn that was
        // still streaming (the remaining deltas painted at the prompt's own
        // rows mid-turn).
        if turn_start {
            self.current_own = if std::mem::take(&mut self.peer_turn) {
                0
            } else {
                self.own_started += 1;
                self.own_started
            };
        }
        // One of the user's own turns that was cancelled, possibly before it
        // began: nothing of it is shown, not even that it started.
        let hidden = self.cancel.own_cancelled(self.current_own);
        if turn_start && !hidden {
            self.turn_flag.store(true, Ordering::SeqCst);
            self.turns.turn_started(self.current_own);
            // The loop's synchronous arm.
            let _ = self.turn_in_flight_tx.send(true);
        } else if is_idle {
            self.turn_flag.store(false, Ordering::SeqCst);
        }
        // While a cancelled turn is still draining, its remaining events are
        // dropped and its terminal event yields no idle notification (it
        // must not release a *later* turn from Pending).
        if self.current_own > 0 {
            (hidden, is_idle && !hidden)
        } else {
            let (drop_event, notify_idle, outstanding) =
                suppression_decision(is_idle, self.suppress.load(Ordering::SeqCst));
            self.suppress.store(outstanding, Ordering::SeqCst);
            (drop_event, notify_idle)
        }
    }

    /// Print an event, with the indicator out of its way. The guard covers only
    /// synchronous terminal writes; it is dropped before the idle notification
    /// sends.
    fn show(&mut self, ev: AgentEvent) {
        let is_idle = matches!(ev, AgentEvent::Done);
        let mut ind = lock_indicator(&self.indicator);
        // Nothing may be printed on top of the indicator's rows.
        ind.clear();
        if matches!(ev, AgentEvent::TurnStart) {
            ind.start();
        }
        if self.state.capture_thinking {
            if let AgentEvent::Thinking { text } = &ev {
                ind.push_thinking(text);
            }
        }
        let mark = match &ev {
            AgentEvent::Error { .. } => Mark::Err,
            _ => Mark::Ok,
        };
        self.at_line_start = event_ends_at_line_start(
            &ev,
            self.show_thinking,
            self.state.capture_thinking,
            self.state.show_tool_results,
            self.at_line_start,
        );
        // An idle-time notice goes to the input loop, which clears
        // the prompt block (the peers' band included) before printing
        // it; printed from here it would land at the idle prompt's
        // caret behind the renderer's back and strand the band.
        let in_flight = self.turn_flag.load(Ordering::SeqCst);
        let line = idle_notice_line(&ev, in_flight, &self.state.theme);
        let handed = match (&self.notice_tx, line) {
            (Some(tx), Some(line)) => tx.send(Notice::Err(line)).is_ok(),
            _ => false,
        };
        if !handed {
            display_event(ev, self.show_thinking, &mut self.state);
        }
        // A failed turn's clock stops at the error; the `Done` behind
        // it then finds no run left to close.
        if is_idle || mark == Mark::Err {
            ind.finish(mark);
        } else {
            ind.paint(self.at_line_start);
        }
    }

    /// An event of a cancelled turn: its output is discarded, so it gets no
    /// completion line either.
    fn discard(&mut self, is_idle: bool) {
        let mut ind = lock_indicator(&self.indicator);
        ind.clear();
        ind.abandon_run();
        if is_idle {
            // The cancelled turn ended: start the next one from a clean slate.
            self.state.reset();
            crate::scroll::close_line();
            self.at_line_start = true;
        }
    }
}

/// The styled line of an `Info` event that arrived with no turn in flight —
/// the line `display_event` would print — or `None` for every event the
/// display task keeps printing itself. At rest the prompt block (the peers'
/// band, the prompt, its hint) owns the rows at the caret, and only the input
/// loop, which owns the renderer, can clear it before the line prints.
pub(super) fn idle_notice_line(
    ev: &AgentEvent,
    turn_in_flight: bool,
    theme: &Theme,
) -> Option<String> {
    match ev {
        AgentEvent::Info { message } if !turn_in_flight => {
            Some(style_rows(theme, Role::Info, &format!("[info] {message}")))
        }
        _ => None,
    }
}

/// Display-side decision for one agent event while `outstanding` cancellations
/// are still draining. Returns `(drop_event, notify_idle, new_outstanding)`.
///
/// With nothing outstanding the event passes through: show the event, and
/// notify idle on a terminal one. With a cancellation outstanding, every
/// event is dropped up to and including that turn's terminal event, which
/// consumes exactly one outstanding cancellation and sends no idle. Since the
/// event channel is FIFO and every turn emits exactly one terminal event, this
/// suppresses precisely the cancelled turn's remainder — even when a new prompt
/// was already submitted.
pub(super) fn suppression_decision(is_terminal: bool, outstanding: usize) -> (bool, bool, usize) {
    if outstanding == 0 {
        (false, is_terminal, 0)
    } else if is_terminal {
        (true, false, outstanding - 1)
    } else {
        (true, false, outstanding)
    }
}
