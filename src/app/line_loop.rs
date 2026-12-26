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
            req = async {
                match line_loop.approval_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending::<Option<ApprovalRequest>>().await,
                }
            }, if !line_loop.prompt_state.is_awaiting_approval() && line_loop.approval_rx.is_some() => {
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
            }, if line_loop.prompt_state.is_awaiting_approval() => {
                line_loop.prompt_state = PromptState::Pending;
                if interactive {
                    say_withdrawn(&line_loop.state);
                    line_loop.resume_indicator();
                }
            }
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
    // When exiting AwaitingApproval via the shutdown route, send false (deny) to the
    // agent's oneshot::Receiver to avoid leaving it dangling.
    if let PromptState::AwaitingApproval(resp_tx) =
        std::mem::replace(&mut line_loop.prompt_state, PromptState::Ready)
    {
        let _ = resp_tx.send(Verdict::No);
    }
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
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    /// The loop with the channels around it; the test plays agent and display.
    struct Rig {
        stdin: tokio::io::DuplexStream,
        prompts: mpsc::Receiver<AgentInput>,
        questions: mpsc::Sender<ApprovalRequest>,
        idle: mpsc::Sender<()>,
        task: tokio::task::JoinHandle<()>,
        _shutdown: watch::Sender<bool>,
        _dir: tempfile::TempDir,
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let state = super::super::tests::build_state(dir.path());
        rig_with(dir, state, false)
    }

    fn rig_with(dir: tempfile::TempDir, state: Arc<ReplState>, interactive: bool) -> Rig {
        let (stdin, reader) = tokio::io::duplex(1024);
        let (input_tx, prompts) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (idle, agent_idle_rx) = mpsc::channel(8);
        let (questions, approval_rx) = mpsc::channel(8);
        let channels = InputLoopChannels {
            input_tx,
            shutdown_tx: shutdown_tx.clone(),
            shutdown_rx,
            agent_idle_rx,
            approval_rx,
            turn_in_flight_rx: None,
            notice_rx: None,
        };
        Rig {
            stdin,
            prompts,
            questions,
            idle,
            task: tokio::spawn(run_input_loop_line(reader, state, channels, interactive)),
            _shutdown: shutdown_tx,
            _dir: dir,
        }
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    impl Rig {
        async fn line(&mut self, line: &str) {
            self.stdin
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }

        async fn prompt(&mut self) -> String {
            let next = tokio::time::timeout(Duration::from_secs(5), self.prompts.recv());
            match next.await.expect("a prompt arrives") {
                Some(AgentInput::UserPrompt(text)) => text,
                other => panic!("expected a prompt, got {other:?}"),
            }
        }

        async fn ask(&self) -> oneshot::Receiver<Verdict> {
            let (response, answer) = oneshot::channel();
            self.questions
                .send(ApprovalRequest {
                    asker: None,
                    tool_name: "bash".into(),
                    args: serde_json::json!({}),
                    response,
                })
                .await
                .unwrap();
            settle().await;
            answer
        }

        /// End of input, which has to end the loop.
        async fn close(self) {
            let Rig { stdin, task, .. } = self;
            drop(stdin);
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("the end of the input ends the loop")
                .unwrap();
        }
    }

    /// The turn ends with its question open. The notification of its end comes
    /// before or after the loop has seen that.
    #[tokio::test]
    async fn after_a_withdrawn_question_the_next_line_is_a_prompt() {
        for idle_first in [true, false] {
            let mut rig = rig();
            for turn in 0..3 {
                rig.line(&format!("prompt {turn}")).await;
                assert_eq!(rig.prompt().await, format!("prompt {turn}"));
                let answer = rig.ask().await;
                if idle_first {
                    rig.idle.send(()).await.unwrap();
                    settle().await;
                    drop(answer);
                } else {
                    drop(answer);
                    settle().await;
                    rig.idle.send(()).await.unwrap();
                }
            }
            rig.line("y").await;
            assert_eq!(rig.prompt().await, "y");
            rig.idle.send(()).await.unwrap();
            rig.close().await;
        }
    }

    /// Two questions are withdrawn while the turn goes on, a third one is
    /// answered, and the prompt has to wait for the end of the turn.
    #[tokio::test]
    async fn several_questions_of_one_turn_keep_their_answers_apart() {
        let mut rig = rig();
        rig.line("go").await;
        rig.prompt().await;
        drop(rig.ask().await);
        settle().await;
        drop(rig.ask().await);
        settle().await;
        let answer = rig.ask().await;
        rig.line("y").await;
        rig.line("next").await;
        assert_eq!(answer.await.unwrap(), Verdict::Yes);
        settle().await;
        assert!(rig.prompts.try_recv().is_err(), "the turn still runs");
        rig.idle.send(()).await.unwrap();
        assert_eq!(rig.prompt().await, "next");
        rig.idle.send(()).await.unwrap();
        rig.close().await;
    }

    /// On a terminal without raw mode the question's line and the indicator are
    /// both at the bottom of the screen.
    #[tokio::test]
    async fn the_indicator_stands_still_while_a_question_is_open() {
        let sink = super::super::tests::CaptureSink::default();
        let mut indicator = super::super::tests::test_indicator(&sink);
        indicator.start();
        indicator.paint(true);
        let indicator = Arc::new(std::sync::Mutex::new(indicator));
        let state = super::super::tests::test_state_with_indicator(indicator.clone());
        let mut rig = rig_with(tempfile::tempdir().unwrap(), state, true);
        rig.line("go").await;
        rig.prompt().await;
        for withdrawn in [false, true] {
            sink.taken();
            let answer = rig.ask().await;
            assert!(!sink.taken().is_empty(), "it is erased");
            lock_indicator(&indicator).tick();
            lock_indicator(&indicator).paint(true);
            assert_eq!(sink.taken(), "", "over the question");
            if withdrawn {
                drop(answer);
                settle().await;
            } else {
                rig.line("y").await;
                assert_eq!(answer.await.unwrap(), Verdict::Yes);
                settle().await;
            }
            assert!(!sink.taken().is_empty(), "it is back");
            lock_indicator(&indicator).tick();
            assert!(!sink.taken().is_empty(), "and goes on");
        }
        rig.idle.send(()).await.unwrap();
        rig.close().await;
    }

    /// The question, its end, the end of the turn and a line all come at once,
    /// so that the loop meets them in any order.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_question_withdrawn_while_its_line_is_read_loses_neither() {
        for round in 0..200 {
            let mut rig = rig();
            rig.line("go").await;
            rig.prompt().await;
            let (response, answer) = oneshot::channel();
            rig.questions
                .send(ApprovalRequest {
                    asker: None,
                    tool_name: "bash".into(),
                    args: serde_json::json!({}),
                    response,
                })
                .await
                .unwrap();
            let idle = rig.idle.clone();
            let turn = tokio::spawn(async move {
                for _ in 0..round % 20 {
                    tokio::task::yield_now().await;
                }
                let mut answer = answer;
                let answered = answer.try_recv().is_ok();
                drop(answer);
                idle.send(()).await.unwrap();
                answered
            });
            rig.line("second").await;
            rig.line("third").await;
            // The line was an answer if the agent got it, otherwise a prompt.
            let answered = turn.await.unwrap();
            let next = rig.prompt().await;
            if answered {
                assert_eq!(next, "third");
            } else if next == "second" {
                rig.idle.send(()).await.unwrap();
                assert_eq!(rig.prompt().await, "third");
            }
            rig.idle.send(()).await.unwrap();
            rig.close().await;
        }
    }

    /// A turn that ends before the loop runs again is not waited for for ever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_that_ends_at_once_releases_the_loop() {
        let mut rig = rig();
        for turn in 0..2000 {
            rig.line(&turn.to_string()).await;
            assert_eq!(rig.prompt().await, turn.to_string());
            rig.idle.send(()).await.unwrap();
        }
        rig.close().await;
    }

    /// A question of another agent's turn, asked while the loop waits for a
    /// line: notifications of earlier turns do not end the wait for this one.
    #[tokio::test]
    async fn a_question_at_rest_waits_for_its_own_turn() {
        let mut rig = rig();
        for _ in 0..3 {
            rig.idle.send(()).await.unwrap();
        }
        let answer = rig.ask().await;
        drop(answer);
        settle().await;
        rig.line("next").await;
        settle().await;
        assert!(rig.prompts.try_recv().is_err(), "the turn still runs");
        rig.idle.send(()).await.unwrap();
        assert_eq!(rig.prompt().await, "next");
        rig.idle.send(()).await.unwrap();
        rig.close().await;
    }
}
