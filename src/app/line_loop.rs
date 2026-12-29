use super::*;

/// Line-oriented input loop (original behaviour, used for non-interactive / test mode).
pub(super) async fn run_input_loop_line<R>(
    reader: R,
    state: Arc<ReplState>,
    channels: InputLoopChannels,
    interactive: bool,
) where
    R: AsyncRead + Unpin,
{
    let InputLoopChannels {
        input_tx,
        shutdown_tx,
        mut shutdown_rx,
        agent_idle_rx,
        approval_rx,
        turn_in_flight_rx: _,
        notice_rx,
    } = channels;
    // Nothing here drains the notices: dropping the receiver makes the
    // display task's send fail, so it prints them itself.
    drop(notice_rx);
    let buffered = BufReader::new(reader);
    let mut lines = buffered.lines();
    let mut line_loop = LineLoop {
        held_line: None,
        approval_rx: Some(approval_rx),
        prompt_state: PromptState::Ready,
        agent_idle_rx,
        input_tx,
        state,
        interactive,
    };
    loop {
        if interactive && line_loop.prompt_state.is_ready() {
            print_prompt();
        }
        let ready = line_loop.prompt_state.is_ready();
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            // Only wait for AI response completion when in Pending state (stdin is paused)
            res = line_loop.agent_idle_rx.recv(), if line_loop.prompt_state.is_pending() => {
                match res {
                    Some(()) => {
                        line_loop.prompt_state = PromptState::Ready;
                        // Prompt will be redrawn at the top of the next loop iteration
                    }
                    None => break, // display_task terminated -> no more events coming
                }
            }
            // Approval request arrived (only when not AwaitingApproval).
            req = next_approval_request(&mut line_loop.approval_rx), if !line_loop.prompt_state.is_awaiting_approval() && line_loop.approval_rx.is_some() => {
                match req {
                    Some(req) => line_loop.on_approval_request(req),
                    None => {
                        // Approval channel closed -> don't wait anymore
                        line_loop.approval_rx = None;
                    }
                }
            }
            // Nobody waits for the answer any more: the turn is over, or its
            // backend gave the call up. The next line is a prompt again, once
            // the turn has ended; the notification of that may be here already.
            _ = async {
                match &mut line_loop.prompt_state {
                    PromptState::AwaitingApproval(answer) => answer.closed().await,
                    _ => std::future::pending().await,
                }
            }, if line_loop.prompt_state.is_awaiting_approval() => line_loop.on_approval_withdrawn(),
            // Read from stdin when Ready or AwaitingApproval
            next = async {
                match line_loop.held_line.take_if(|_| ready) {
                    Some(line) => Ok(Some(line)),
                    None => lines.next_line().await,
                }
            }, if line_loop.prompt_state.is_ready() || line_loop.prompt_state.is_awaiting_approval() => {
                match next {
                    Ok(Some(line)) => {
                        if line_loop.on_line(line).await == Flow::Exit {
                            break;
                        }
                    }
                    Ok(None) => break, // EOF (Ctrl+D)
                    Err(_) => break,
                }
            }
        }
    }
    line_loop.prompt_state.deny_open_approval();
    let _ = shutdown_tx.send(true);
}

/// What the arms of the line-oriented loop share.
struct LineLoop {
    /// A line that was read as an answer when its question was already closed.
    /// It is the next prompt.
    held_line: Option<String>,
    /// Once the approval channel closes, set to `None` and switch to `pending()` wait (avoid busy loop)
    approval_rx: Option<mpsc::Receiver<ApprovalRequest>>,
    prompt_state: PromptState,
    agent_idle_rx: mpsc::Receiver<()>,
    input_tx: mpsc::Sender<AgentInput>,
    state: Arc<ReplState>,
    interactive: bool,
}

impl LineLoop {
    fn on_approval_request(&mut self, req: ApprovalRequest) {
        // Seen from `Ready`, this turn is another agent's, and
        // the notifications so far are about earlier ones. They
        // go before the look at the question: one that is still
        // open then proves that its turn is not over.
        if self.prompt_state.is_ready() {
            while self.agent_idle_rx.try_recv().is_ok() {}
        }
        if req.response.is_closed() {
            return;
        }
        if self.interactive {
            // The question's line has to stay as it is until it is closed.
            lock_indicator(&self.state.indicator).suspend();
            let theme = &self.state.theme;
            raw_println(false, "");
            println!("{}", theme.out(Role::Confirm, &approval_text(&req)));
            print!("{}", theme.out(Role::Confirm, "approve? [y/N]: "));
            let _ = std::io::stdout().flush();
        }
        self.prompt_state = PromptState::AwaitingApproval(req.response);
    }

    fn on_approval_withdrawn(&mut self) {
        self.prompt_state = PromptState::Pending;
        if self.interactive {
            say_withdrawn(&self.state);
            self.resume_indicator();
        }
    }

    /// A line from stdin: the answer to an open question, or what is submitted.
    async fn on_line(&mut self, line: String) -> Flow {
        let trimmed = line.trim_end_matches('\r').trim().to_string();

        // If AwaitingApproval, interpret input as y/N and send response to agent
        if self.prompt_state.is_awaiting_approval() {
            self.answer_approval(line, &trimmed);
            return Flow::Stay;
        }

        // What is there now is about past turns. It goes before the
        // line is handed over: the turn that line starts may end
        // before this loop runs again.
        while self.agent_idle_rx.try_recv().is_ok() {}

        // A `!` line runs in the shell here too. There are no
        // keys to poll on this path, so the command is simply
        // awaited to completion — the timeout is what bounds it.
        let classified = crate::shell::classify_line(&trimmed, self.state.shell.enabled);
        if let crate::shell::Line::Shell(cmd) = classified {
            push_history(&self.state, &trimmed).await;
            run_shell_to_completion(cmd, &self.state, &self.input_tx, false).await;
            return Flow::Stay;
        }
        if matches!(classified, crate::shell::Line::ShellUsage) {
            raw_eprintln(false, "usage: !<command>  (runs it in the shell)");
            return Flow::Stay;
        }

        if let Some(rest) = trimmed.strip_prefix('/') {
            return self.run_command(rest).await;
        }
        if trimmed.is_empty() {
            return Flow::Stay;
        }
        // Save to history (persistent + in-memory, skip consecutive duplicates)
        push_history(&self.state, &trimmed).await;
        let prompt = AgentInput::UserPrompt(trimmed);
        if self.input_tx.send(prompt).await.is_err() {
            return Flow::Exit;
        }
        self.prompt_state = PromptState::Pending;
        Flow::Stay
    }

    fn answer_approval(&mut self, line: String, trimmed: &str) {
        let verdict = approval_verdict(trimmed);
        // Stale if the question is still open. Taken before the
        // answer goes out, because the turn may end right after it.
        let mut idle = false;
        while self.agent_idle_rx.try_recv().is_ok() {
            idle = true;
        }
        // Transition to Pending while extracting and sending the oneshot:
        // wait for tool execution -> follow-up -> Done.
        let prev = std::mem::replace(&mut self.prompt_state, PromptState::Pending);
        if let PromptState::AwaitingApproval(resp_tx) = prev {
            if resp_tx.send(verdict).is_err() {
                // Withdrawn while the line was being read.
                self.held_line = Some(line);
                if idle {
                    self.prompt_state = PromptState::Ready;
                }
                if self.interactive {
                    say_withdrawn(&self.state);
                }
            }
        }
        self.resume_indicator();
    }

    /// The question is closed and the cursor at the start of a line.
    fn resume_indicator(&self) {
        let mut indicator = lock_indicator(&self.state.indicator);
        indicator.resume();
        indicator.paint(true);
    }

    async fn run_command(&mut self, rest: &str) -> Flow {
        match handle_repl_command(rest, &self.input_tx, &self.state, false).await {
            CommandResult::Quit => return Flow::Exit,
            CommandResult::SubmittedPrompt => self.prompt_state = PromptState::Pending,
            CommandResult::Continue => {}
            // Raw mode only; here the command has waited itself.
            CommandResult::Background(command) => command.0.await.print(false),
            // No select arm here (line mode has no prompt
            // state to redraw through): the ask outcome is
            // waited for synchronously, out of band. No
            // second ask can be typed while it waits, so
            // there is never more than one pending here.
            CommandResult::SpawnedAsk(mut run) => match run.next().await {
                Some(Ok(text)) => println!("[peer reply] {}: {text}", run.label()),
                Some(Err(why)) => eprintln!("[error] {}: {why}", run.label()),
                None => {}
            },
        }
        Flow::Stay
    }
}

/// The question's line is still open on the screen.
fn say_withdrawn(state: &ReplState) {
    raw_println(false, "");
    let line = "[info] approval request withdrawn";
    raw_eprintln(false, &state.theme.err(Role::Info, line));
}

pub(super) fn print_prompt() {
    print!("> ");
    let _ = std::io::stdout().flush();
}

/// Run a `!` command to completion, printing its output as it arrives and
/// handing the result to the model afterwards.
///
/// Used by the line-oriented loop, which has no key events to poll and so has
/// nothing to cancel with; the raw loop drives the same `ShellRun` from its
/// `select!` instead, so `Esc` can stop it.
pub(super) async fn run_shell_to_completion(
    command: &str,
    state: &Arc<ReplState>,
    input_tx: &mpsc::Sender<AgentInput>,
    raw_mode: bool,
) {
    use crate::shell::{ShellLine, ShellStatus};
    raw_println(
        raw_mode,
        &state.theme.out(Role::ToolName, &format!("$ {command}")),
    );
    let mut run = crate::shell::ShellRun::spawn(command, &state.shell);
    let status = loop {
        match run.next().await {
            Some(ShellLine::Out(l)) => raw_println(raw_mode, &l),
            Some(ShellLine::Err(l)) => raw_eprintln(raw_mode, &l),
            Some(ShellLine::End(status)) => break status,
            None => break ShellStatus::Cancelled,
        }
    };
    print_shell_status(&status, &state.theme, raw_mode);
    if let Some(context) = shell_context(run.finish(status), state) {
        let _ = input_tx.send(context).await;
    }
}

/// Say how a `!` command ended, unless it went well or was cancelled.
pub(super) fn print_shell_status(
    status: &crate::shell::ShellStatus,
    theme: &Theme,
    raw_mode: bool,
) {
    use crate::shell::ShellStatus;
    let line = match status {
        ShellStatus::Exited(0) | ShellStatus::Cancelled => return,
        ShellStatus::Exited(code) => format!("[shell] exit {code}"),
        ShellStatus::TimedOut { after_ms } => format!("[shell] timed out after {after_ms} ms"),
        ShellStatus::Failed(e) => format!("[shell] {e}"),
    };
    raw_eprintln(raw_mode, &theme.err(Role::Failure, &line));
}

/// A finished `!` command as the model is told of it, if it is to be.
pub(super) fn shell_context(
    outcome: crate::shell::ShellOutcome,
    state: &ReplState,
) -> Option<AgentInput> {
    state.shell.context.then(|| AgentInput::Context {
        text: crate::shell::context_message(&outcome),
        source: crate::agent::ContextSource::Shell {
            command: outcome.command.clone(),
            status: outcome.status.describe(),
        },
    })
}

#[cfg(test)]
#[path = "../../tests/unit/app/line_loop.rs"]
mod tests;
