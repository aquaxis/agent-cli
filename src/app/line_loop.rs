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
        mut agent_idle_rx,
        approval_rx,
        turn_in_flight_rx: _,
        notice_rx,
    } = channels;
    // Nothing here drains the notices: dropping the receiver makes the
    // display task's send fail, so it prints them itself.
    drop(notice_rx);
    let buffered = BufReader::new(reader);
    let mut lines = buffered.lines();
    let mut prompt_state = PromptState::Ready;
    // Once the approval channel closes, set to `None` and switch to `pending()` wait (avoid busy loop)
    let mut approval_rx: Option<mpsc::Receiver<ApprovalRequest>> = Some(approval_rx);
    // A line that was read as an answer when its question was already closed.
    // It is the next prompt.
    let mut held_line: Option<String> = None;
    loop {
        if interactive && prompt_state.is_ready() {
            print_prompt();
        }
        let ready = prompt_state.is_ready();
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            // Only wait for AI response completion when in Pending state (stdin is paused)
            res = agent_idle_rx.recv(), if prompt_state.is_pending() => {
                match res {
                    Some(()) => {
                        prompt_state = PromptState::Ready;
                        // Prompt will be redrawn at the top of the next loop iteration
                    }
                    None => break, // display_task terminated -> no more events coming
                }
            }
            // Approval request arrived (only when not AwaitingApproval).
            req = async {
                match approval_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending::<Option<ApprovalRequest>>().await,
                }
            }, if !prompt_state.is_awaiting_approval() && approval_rx.is_some() => {
                match req {
                    Some(req) => {
                        // Seen from `Ready`, this turn is another agent's, and
                        // the notifications so far are about earlier ones. They
                        // go before the look at the question: one that is still
                        // open then proves that its turn is not over.
                        if prompt_state.is_ready() {
                            while agent_idle_rx.try_recv().is_ok() {}
                        }
                        if req.response.is_closed() {
                            continue;
                        }
                        if interactive {
                            raw_println(false, "");
                            println!(
                                "{}",
                                state.theme.out(
                                    Role::Confirm,
                                    &approval_text(&req),
                                )
                            );
                            print!("{}", state.theme.out(Role::Confirm, "approve? [y/N]: "));
                            let _ = std::io::stdout().flush();
                        }
                        prompt_state = PromptState::AwaitingApproval(req.response);
                    }
                    None => {
                        // Approval channel closed -> don't wait anymore
                        approval_rx = None;
                    }
                }
            }
            // Nobody waits for the answer any more: the turn is over, or its
            // backend gave the call up. The next line is a prompt again, once
            // the turn has ended; the notification of that may be here already.
            _ = async {
                match &mut prompt_state {
                    PromptState::AwaitingApproval(answer) => answer.closed().await,
                    _ => std::future::pending().await,
                }
            }, if prompt_state.is_awaiting_approval() => {
                prompt_state = PromptState::Pending;
                if interactive {
                    say_withdrawn(&state);
                }
            }
            // Read from stdin when Ready or AwaitingApproval
            next = async {
                match held_line.take_if(|_| ready) {
                    Some(line) => Ok(Some(line)),
                    None => lines.next_line().await,
                }
            }, if prompt_state.is_ready() || prompt_state.is_awaiting_approval() => {
                match next {
                    Ok(Some(line)) => {
                        let trimmed = line.trim_end_matches('\r').trim().to_string();

                        // If AwaitingApproval, interpret input as y/N and send response to agent
                        if prompt_state.is_awaiting_approval() {
                            let verdict = approval_verdict(&trimmed);
                            // Stale if the question is still open. Taken before the
                            // answer goes out, because the turn may end right after it.
                            let mut idle = false;
                            while agent_idle_rx.try_recv().is_ok() {
                                idle = true;
                            }
                            // Transition to Pending while extracting and sending the oneshot:
                            // wait for tool execution -> follow-up -> Done.
                            let prev = std::mem::replace(&mut prompt_state, PromptState::Pending);
                            if let PromptState::AwaitingApproval(resp_tx) = prev {
                                if resp_tx.send(verdict).is_err() {
                                    // Withdrawn while the line was being read.
                                    held_line = Some(line);
                                    if idle {
                                        prompt_state = PromptState::Ready;
                                    }
                                    if interactive {
                                        say_withdrawn(&state);
                                    }
                                }
                            }
                            continue;
                        }

                        // What is there now is about past turns. It goes before the
                        // line is handed over: the turn that line starts may end
                        // before this loop runs again.
                        while agent_idle_rx.try_recv().is_ok() {}

                        // A `!` line runs in the shell here too. There are no
                        // keys to poll on this path, so the command is simply
                        // awaited to completion — the timeout is what bounds it.
                        let classified = crate::shell::classify_line(&trimmed, state.shell.enabled);
                        if let crate::shell::Line::Shell(cmd) = classified {
                            push_history(&state, &trimmed).await;
                            run_shell_to_completion(cmd, &state, &input_tx, false).await;
                            continue;
                        }
                        if matches!(classified, crate::shell::Line::ShellUsage) {
                            raw_eprintln(false, "usage: !<command>  (runs it in the shell)");
                            continue;
                        }

                        if let Some(rest) = trimmed.strip_prefix('/') {
                            match handle_repl_command(rest, &input_tx, &state, false).await {
                                CommandResult::Quit => break,
                                CommandResult::SubmittedPrompt => {
                                    prompt_state = PromptState::Pending;
                                }
                                CommandResult::Continue => {}
                                // Raw mode only.
                                CommandResult::HandOver => {}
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
                            continue;
                        }
                        if trimmed.is_empty() {
                            continue;
                        }
                        // Save to history (persistent + in-memory, skip consecutive duplicates)
                        {
                            let last_line = state.history.read().await.last().cloned();
                            append_history(&state.history_path, &trimmed, last_line.as_deref());
                        }
                        {
                            let mut h = state.history.write().await;
                            if h.last().map(|last| last == &trimmed).unwrap_or(false) {
                                // Skip consecutive duplicate
                            } else {
                                h.push(trimmed.clone());
                                let len = h.len();
                                if len > HISTORY_LIMIT {
                                    h.drain(..len - HISTORY_LIMIT);
                                }
                            }
                        }
                        if input_tx.send(AgentInput::UserPrompt(trimmed)).await.is_err() {
                            break;
                        }
                        prompt_state = PromptState::Pending;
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
        std::mem::replace(&mut prompt_state, PromptState::Ready)
    {
        let _ = resp_tx.send(Verdict::No);
    }
    let _ = shutdown_tx.send(true);
}

/// The question's line is still open on the screen.
fn say_withdrawn(state: &ReplState) {
    raw_println(false, "");
    let line = "[info] approval request withdrawn";
    raw_eprintln(false, &state.theme.err(Role::Info, line));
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
            task: tokio::spawn(run_input_loop_line(reader, state, channels, false)),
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
