//! What the raw input loop does with the terminal's events: a burst of them is
//! served as a whole, and the screen is put in order once behind it.

use crossterm::event::{KeyEventKind, MouseButton, MouseEvent, MouseEventKind};

use super::*;

/// What a burst of events leaves to do behind its last one.
#[derive(Default)]
struct Burst {
    /// Set by a wheel report that moved the view, so a burst of notches is
    /// drawn once, after the whole drain.
    scroll_dirty: bool,
    /// Set by a finished drag, reported once the screen is back the way the
    /// user expects it.
    copied: Option<crate::clip::Outcome>,
}

impl RawLoop {
    /// Serve an event and everything already queued behind it. `Flow::Exit`
    /// (quit/exit command, EOF, closed channel) ends the input loop at once.
    pub(super) async fn on_events(&mut self, ct_event: CtEvent, history: &[String]) -> Flow {
        let mut burst = Burst::default();
        // The burst discipline the previous drain had: the first event arrived
        // over the channel, and everything the pump already read behind it
        // joins the same pass — a wheel burst still repaints once, after the
        // whole drain.
        let mut batch: Vec<CtEvent> = Vec::with_capacity(4);
        batch.push(ct_event);
        while let Ok(queued) = self.event_rx.try_recv() {
            batch.push(queued);
        }
        for ct_event in batch.into_iter() {
            match ct_event {
                CtEvent::Resize(..) => self.resized = Some(std::time::Instant::now()),
                CtEvent::Mouse(mouse_event) => self.on_mouse(mouse_event, &mut burst).await,
                CtEvent::Key(key_event) => match self.on_key(key_event, history).await {
                    Flow::Stay => {}
                    Flow::Exit => return Flow::Exit,
                },
                _ => {}
            }
        }
        self.after_burst(burst).await;
        Flow::Stay
    }

    /// The screen behind a burst: the scrolled view taken, redrawn or left, and
    /// the report of a finished drag.
    async fn after_burst(&mut self, burst: Burst) {
        let Burst {
            scroll_dirty,
            copied,
        } = burst;
        if scroll_dirty {
            if self.overlay.view_active() || self.overlay.has_selection() {
                if !self.overlay.is_active() {
                    lock_indicator(&self.state.indicator).suspend();
                    self.renderer.clear_block(&mut self.stdout, false);
                    self.overlay.enter(&mut self.stdout);
                }
            } else if self.overlay.is_active() {
                self.overlay.leave(&mut self.stdout);
                lock_indicator(&self.state.indicator).resume();
                self.renderer.reset();
            }
        }
        // A scrolled screen is redrawn a few times a second: the pinned
        // spinner stays alive while the indicator's own block is
        // suspended, and anything a running turn wrote underneath is
        // repaired.
        if self.overlay.is_active() && (scroll_dirty || self.scrolled_needs_refresh()) {
            self.overlay
                .step_spinners(&mut lock_indicator(&self.state.indicator), false);
            self.draw_scrolled(scroll_dirty || self.prompt_state.is_pending())
                .await;
        } else if scroll_dirty && !self.prompt_state.is_shell() {
            // Back on the live screen: put the prompt back where it was.
            self.render_prompt().await;
        }
        // What a finished drag copied. Reported after the screen has been
        // restored, so the line lands in the log rather than on a screen that
        // is about to be redrawn over it.
        if let Some(outcome) = copied {
            let role = if outcome.is_failure() {
                Role::Failure
            } else {
                Role::Info
            };
            let msg = format!("[clip] {}", outcome.message());
            let hold = self.renderer.surrender(&mut self.stdout);
            raw_eprintln(true, &self.state.theme.err(role, &msg));
            if !self.prompt_state.is_pending() {
                self.renderer.reset_holding(hold);
                self.render_prompt().await;
            }
        }
    }

    async fn on_mouse(&mut self, mouse_event: MouseEvent, burst: &mut Burst) {
        if self.state.scroll
            && matches!(
                mouse_event.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            )
        {
            self.on_wheel(mouse_event.kind == MouseEventKind::ScrollUp, burst);
            return;
        }
        // A click is aimed at the progress indicator: clicking its block
        // switches the live `thinking` view between the last few rows and
        // everything the terminal can hold. While the view is scrolled the
        // block is not on screen, so there is nothing to click. The gate opens
        // only while a turn runs (`is_pending()`) — the toggle targets the
        // running display — and the block rules keep the spinner-and-elapsed
        // row out of the hit range, so a click on the log never toggles
        // anything.
        if self.prompt_state.is_pending()
            && !self.overlay.is_active()
            && matches!(mouse_event.kind, MouseEventKind::Down(MouseButton::Left))
            && self.click_is_on_the_indicator(mouse_event.row).await
        {
            lock_indicator(&self.state.indicator).toggle_expanded();
            return;
        }
        // Not the indicator: fall through, so a drag that starts on the log
        // during a turn still selects.

        // Dragging the left button over the log selects it and copies on
        // release. `Shift` is left to the terminal: its own selection is the
        // override users already know, and a terminal that reports a shifted
        // drag must not have it taken away here. The drag runs mid-turn too
        // (R6.2): a press, a drag and its release resolve against the rows the
        // screen actually draws while the agent operates — the running
        // display's rows live below the log's own rows, so the selection covers
        // exactly the log rows the screen shows.
        if self.state.scroll
            && self.state.mouse_select
            && !mouse_event.modifiers.contains(KeyModifiers::SHIFT)
        {
            self.on_drag(mouse_event, burst);
        }
    }

    /// The wheel scrolls the session log behind the prompt, which stays where
    /// it is. The keyboard is untouched: the arrows still move within the line
    /// and through the history. The wheel is a log operation, so it runs while
    /// a turn is in flight too (R6.1): the alternate screen takes over from the
    /// beat for as long as the view is off the bottom (the zone hides its
    /// writes, `overlay.enter` → `zone_hide`), and the turn keeps streaming
    /// into the record underneath.
    fn on_wheel(&mut self, up: bool, burst: &mut Burst) {
        let width = PromptRenderer::terminal_width();
        // The view's offset counts rows from the live screen, so the clamp
        // reads the live screen's body: no marker row, whichever side of the
        // bottom the view is on. The drawer slices the marker's row off the
        // bottom of the body (`slice_offset`), so the furthest offset still
        // shows the log's first row at the top, and the first notch clamps
        // exactly like every later one. The budget reads the screen's state
        // live: a running turn (or an approval prompt) makes the block taller,
        // so the wheel clamps against the body the turn actually keeps.
        let body = self.log_rows(width, false);
        if self.overlay.wheel(up, width, body) {
            burst.scroll_dirty = true;
        }
    }

    /// Rows of the screen the log has above the pinned block, which with
    /// `marker` includes the scrolled view's marker row.
    fn log_rows(&self, width: usize, marker: bool) -> usize {
        let peer_lines = live_peer_lines(
            &self.state.registry_dir,
            &self.state.id,
            self.state.team.as_deref(),
            width,
            lock_indicator(&self.state.indicator).peer_spinner_glyph(),
        )
        .len();
        let bottom_rows = bottom_block_rows(
            &self.prompt_state,
            &self.input_state,
            width,
            peer_lines,
            marker,
        );
        crate::scroll::body_rows(terminal_height(), bottom_rows)
    }

    /// The armed zone owns the standing shape: its beat bookkeeping knows the
    /// clock block's absolute rows, so the question is answered from the zone's
    /// own truth and no pump round-trip is spent. Unarmed, the indicator's rule
    /// asks the pump — the only thread that may touch crossterm's reader — so
    /// nothing is asked behind another consumer's back. Without an answer in
    /// time the click changes nothing, so the elapsed display cannot surface
    /// from a stale answer. Both rules keep the spinner-and-elapsed row out:
    /// the indicator's rule excludes its block's first row, the zone's rule its
    /// clock block's last row.
    async fn click_is_on_the_indicator(&self, row: u16) -> bool {
        if zone_armed() {
            return zone_click_hits_clock(row);
        }
        let painted = lock_indicator(&self.state.indicator).painted_rows();
        match cursor_position_via_pump(self.pump_query_tx.as_ref()).await {
            Ok((_, cursor_row)) => click_hits_indicator(painted, cursor_row, row),
            Err(_) => false,
        }
    }

    fn on_drag(&mut self, mouse_event: MouseEvent, burst: &mut Burst) {
        let width = PromptRenderer::terminal_width();
        // Unlike the wheel, which clamps against the marker-free live body (it
        // passes `false`), the drag counts the marker row whenever the view is
        // off the bottom, so a press, a drag and its release resolve against
        // the rows the screen actually draws — the prompt span's rows, the
        // elapsed row and the marker included.
        let view_moved = self.overlay.view_active();
        let body = self.log_rows(width, view_moved);
        let row = mouse_event.row as usize;
        let col = mouse_event.column as usize;
        match mouse_event.kind {
            MouseEventKind::Down(MouseButton::Left) if row < body => {
                // A press on the log starts a drag without painting: the empty
                // one-cell selection is not on screen, so the click costs
                // nothing until the gesture writes something (a click displays
                // no prompt and leaves the screen untouched).
                self.overlay
                    .begin_selection(crate::select::Point::new(row, col));
            }
            MouseEventKind::Drag(MouseButton::Left) if self.overlay.has_selection() => {
                // Clamped so dragging past the edge of the log selects to the
                // edge rather than into the prompt.
                let at = crate::select::Point::new(row.min(body.saturating_sub(1)), col.min(width));
                if self.overlay.extend_selection(at) {
                    burst.scroll_dirty = true;
                }
            }
            MouseEventKind::Up(MouseButton::Left) if self.overlay.has_selection() => {
                self.end_drag(width, body, view_moved, burst);
            }
            _ => {}
        }
    }

    /// The button was released: copy what was selected and give the screen back.
    fn end_drag(&mut self, width: usize, body: usize, view_moved: bool, burst: &mut Burst) {
        let Some(sel) = self.overlay.take_selection() else {
            return;
        };
        // The slice is taken at release, at the view offset the release belongs
        // to: a turn streaming lines under the drag changes which transcript
        // rows the screen shows, and the copy has to be the range the screen
        // highlighted at release — not the range anchored to where the press
        // happened.
        if !sel.is_empty() {
            let offset = slice_offset(self.overlay.view.offset(), usize::from(view_moved));
            let rows = body_slice_at(width, body, offset);
            let text = crate::select::selected_text(&rows, &sel);
            let outcome = crate::clip::copy(&text, &self.state.copy_command, |seq| {
                let mut err = std::io::stderr();
                err.write_all(seq.as_bytes())?;
                err.flush()
            });
            // An empty report is no report: a gesture that touched nothing does
            // not get a line of its own.
            if !outcome.is_empty() {
                burst.copied = Some(outcome);
            }
        }
        // The release restores the screen the gesture took: a drag's highlight
        // screen and a scrolled view's alternate screen both come back here. A
        // plain click (press+release, nothing drawn, the view un-moved) never
        // took a screen, so it writes nothing at all.
        if self.overlay.is_active() || self.overlay.view_active() {
            burst.scroll_dirty = true;
        }
    }

    async fn on_key(&mut self, key_event: KeyEvent, history: &[String]) -> Flow {
        self.last_key = Some(std::time::Instant::now());
        let pressed = key_event.kind != KeyEventKind::Release;
        if self.overlay.is_active() && pressed && self.return_to_live(&key_event).await {
            return Flow::Stay;
        }
        // While a `!` command runs, the cancel key stops it and every other key
        // is ignored — the prompt is not accepting a line yet. No `CancelToken`
        // is raised: the agent has nothing to do with this.
        if self.prompt_state.is_shell() {
            if is_cancel_key(&key_event) {
                self.cancel_beside_shell();
            }
            return Flow::Stay;
        }
        // Tab completes the slash command being typed. Handled here rather than
        // in `handle_key` because it needs the custom-command list, which lives
        // behind an async lock.
        if key_event.code == KeyCode::Tab && pressed {
            self.complete_command().await;
            return Flow::Stay;
        }

        // Enter on a line of the user's own (the approval's answer is read
        // further down).
        let is_awaiting_approval = self.prompt_state.is_awaiting_approval();
        if !is_awaiting_approval && is_prompt_enter_event(&key_event) {
            return self.on_enter().await;
        }

        if self.prompt_state.is_pending() {
            self.on_key_during_turn(key_event, history).await;
            return Flow::Stay;
        }

        // With sub-agents the same keys cancel a prompt, and the line being
        // typed stays.
        if !is_awaiting_approval
            && is_cancel_key(&key_event)
            && pressed
            && prompts_are_open(&self.state)
        {
            let _ = self.agent_tx.send(AgentInput::Cancel);
            return Flow::Stay;
        }

        // Esc at the approval prompt denies the pending tool and cancels the
        // turn (Ctrl-C keeps its exit meaning there). With sub-agents that is
        // the prompt of the one that asks, and Ctrl-C means the same: it stops
        // one, as at the prompt, and not all of them.
        if is_awaiting_approval
            && (key_event.code == KeyCode::Esc
                || (self.state.team.is_some() && is_cancel_key(&key_event)))
            && pressed
        {
            self.cancel_at_approval().await;
            return Flow::Stay;
        }

        match handle_key(key_event, &mut self.input_state, history) {
            // Only the approval's answer gets here: Enter on any other line was
            // served above.
            Some(KeyAction::Submit(line)) => self.answer_approval(&line).await,
            Some(KeyAction::ClearLine | KeyAction::Continue) => self.render_prompt().await,
            Some(KeyAction::Eof) => return Flow::Exit,
            None => {}
        }
        Flow::Stay
    }

    /// While the view is scrolled the overlay owns the screen. `Esc` returns to
    /// the live view and is consumed there — it must not also cancel the turn
    /// or deny an approval; `Enter` and the exit keys return to it and then
    /// mean what they always mean. Every other key edits the line in the pinned
    /// prompt block, so the arrows keep moving within the line and through the
    /// history.
    ///
    /// Returns whether the key was consumed.
    async fn return_to_live(&mut self, key_event: &KeyEvent) -> bool {
        let ctrl = key_event.modifiers.contains(KeyModifiers::CONTROL);
        let back_to_live = matches!(key_event.code, KeyCode::Esc)
            || is_prompt_enter_event(key_event)
            || (ctrl && matches!(key_event.code, KeyCode::Char('c') | KeyCode::Char('d')));
        if !back_to_live {
            return false;
        }
        self.overlay.leave(&mut self.stdout);
        lock_indicator(&self.state.indicator).resume();
        self.renderer.reset();
        if key_event.code != KeyCode::Esc {
            // Enter / Ctrl-C / Ctrl-D fall through to their usual handling, now
            // on the live screen.
            return false;
        }
        // The prompt returns in every state: the line the user was typing is
        // kept, the approval prompt is re-shown as it was, and mid-turn the
        // prompt draws beneath the streamed output while the turn keeps
        // running. The indicator's clock comes back with the screen: the next
        // tick repaints the block in place, so the elapsed time never lands
        // over the redrawn prompt.
        if let Some((role, prompt)) = esc_return_redraw(&self.prompt_state) {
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
        true
    }

    /// The cancel key while a `!` command holds the prompt.
    fn cancel_beside_shell(&self) {
        let stopping = self.shell_run.as_ref().map(|run| run.is_stopping());
        match cancel_target(stopping, prompts_are_open(&self.state)) {
            CancelTarget::Shell => {
                if let Some(run) = self.shell_run.as_ref() {
                    run.cancel();
                }
                let line = "[info] cancelled by user";
                raw_eprintln(true, &self.state.theme.err(Role::Info, line));
            }
            CancelTarget::Turn => {
                let _ = self.agent_tx.send(AgentInput::Cancel);
            }
            CancelTarget::Nothing => {}
        }
    }

    async fn custom_names(&self) -> Vec<String> {
        let commands = self.state.commands.read().await;
        commands.iter().map(|c| c.name.clone()).collect()
    }

    async fn complete_command(&mut self) {
        let customs = self.custom_names().await;
        if let Some(completed) = command_completion(&self.input_state.line, &customs) {
            self.input_state.line = completed;
            self.input_state.move_end();
        }
        self.render_prompt().await;
    }

    /// Enter on a line of the user's own. The line is routed before it is taken
    /// off the editor, so one that is refused stays typed.
    async fn on_enter(&mut self) -> Flow {
        // A bare Enter touches nothing, in every state.
        if self.input_state.line.is_empty() {
            return Flow::Stay;
        }
        // The question it was meant to answer has gone, and it must not send
        // the line that came back.
        if self
            .enter_ignored_until
            .take_if(|until| std::time::Instant::now() < *until)
            .is_some()
        {
            return Flow::Stay;
        }
        let customs = self.custom_names().await;
        let class = classify_submission(&self.input_state.line, self.state.shell.enabled, &customs);
        let busy = self.prompt_state.is_pending()
            || turn_holds_the_order(&self.state)
            || !self.queue.is_empty();
        match route_submission(class, busy, self.shell_run.is_some()) {
            Route::Ignore => {}
            Route::RefuseShell => {
                let line = "[shell] a command is still running (Esc stops it)";
                self.view().notice(Role::Info, line).await;
            }
            Route::Queue => {
                let line = self.input_state.submit().trim().to_string();
                push_history(&self.state, &line).await;
                let queued = queued_notice(&line, PromptRenderer::terminal_width());
                self.queue.push(line);
                self.view().notice(Role::Info, &queued).await;
            }
            Route::Cancel => {
                let line = self.input_state.submit();
                push_history(&self.state, line.trim()).await;
                self.renderer.finish_line(
                    &mut self.stdout,
                    &self.state.theme,
                    Role::PromptSymbol,
                    PROMPT,
                    &line,
                );
                self.request_cancel().await;
            }
            Route::Run => {
                let line = self.input_state.submit();
                let (view, work, _) = self.parts();
                return submit_line(view, work, &line, true).await;
            }
        }
        Flow::Stay
    }

    async fn request_cancel(&mut self) {
        let (view, work, queue) = self.parts();
        request_cancel(
            view,
            work.prompt_state,
            queue,
            work.own_turns,
            work.shell_run.as_ref(),
        )
        .await;
    }

    /// During Pending the editing buffer keeps working (R7.2): characters,
    /// pastes, backspaces and the rest edit the line and its caret live, and
    /// the prompt span repaints per edit. Enter and Tab were served before; ESC
    /// and Ctrl-C cancel.
    async fn on_key_during_turn(&mut self, key_event: KeyEvent, history: &[String]) {
        if is_cancel_key(&key_event) {
            self.request_cancel().await;
        } else if pending_edit_dispatch_key(&key_event) {
            // The editing keys: handled by the shared `handle_key` dispatch,
            // and the span repaints.
            match handle_key(key_event, &mut self.input_state, history) {
                Some(KeyAction::ClearLine | KeyAction::Continue) => {
                    self.view().paint().await;
                }
                // During Pending the session is still working, and the cancel
                // keys above are the way to interrupt: the EOF key is ignored.
                Some(KeyAction::Eof) => {}
                // Enter was served before, in every shape: the dispatch cannot
                // produce it here.
                Some(KeyAction::Submit(_)) | None => {}
            }
        }
    }

    async fn cancel_at_approval(&mut self) {
        let prev = std::mem::replace(&mut self.prompt_state, PromptState::Ready);
        if let PromptState::AwaitingApproval(resp_tx) = prev {
            let _ = resp_tx.send(Verdict::Cancel);
        }
        // The stowed mid-turn buffer comes back with the denial (R7.6): the
        // text typed while the turn ran was never ours to drop.
        self.input_state = self.stowed_input.take().unwrap_or_default();
        if self.state.team.is_some() {
            self.prompt_state = resting_state(self.shell_run.is_some());
            self.renderer.clear_block(&mut self.stdout, false);
            self.renderer.reset();
            if self.prompt_state.is_ready() {
                self.view().paint().await;
            }
            return;
        }
        let shell_running = self.shell_run.is_some();
        let (view, work, queue) = self.parts();
        cancel_turn(
            view,
            work.prompt_state,
            queue,
            work.own_turns,
            shell_running,
        )
        .await;
    }

    /// Approval response: y/N
    async fn answer_approval(&mut self, line: &str) {
        let verdict = approval_verdict(line.trim());
        // Drain stale idle notifications, before the answer lets the turn go
        // on.
        while self.agent_idle_rx.try_recv().is_ok() {}
        let prev = std::mem::replace(&mut self.prompt_state, PromptState::Pending);
        let answered = match prev {
            PromptState::AwaitingApproval(resp_tx) => resp_tx.send(verdict).is_ok(),
            _ => false,
        };
        // The answer returns the REPL to the running state: the approval span
        // retires and the next beat takes the screen's bottom row back for the
        // clock.
        zone_span_retire();
        // The stowed mid-turn buffer comes back for the prompt's return (R7.6),
        // fresh under the y/N answer the user gave.
        self.input_state = self.stowed_input.take().unwrap_or_default();
        // Echo the approval response, then move to next line
        self.renderer.finish_line(
            &mut self.stdout,
            &self.state.theme,
            Role::Confirm,
            APPROVAL_PROMPT,
            line,
        );
        if self.state.team.is_some() {
            // No turn runs here: the prompt is free.
            self.prompt_state = resting_state(self.shell_run.is_some());
            if !answered {
                let line = "[info] approval request withdrawn";
                raw_eprintln(true, &self.state.theme.err(Role::Info, line));
            }
        } else if !answered && self.own_turns.all_ended(&self.state.turns) {
            // The turn that asked is gone: no end of it will come to wait for.
            self.prompt_state = resting_state(self.shell_run.is_some());
        }
        // The turn continues: hand the bottom rows back to the indicator.
        lock_indicator(&self.state.indicator).resume();
        // Enter works on that buffer again, so it has to be visible.
        if zone_armed() || self.prompt_state.is_ready() {
            self.view().paint().await;
        }
    }
}
