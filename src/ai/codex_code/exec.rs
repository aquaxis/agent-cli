//! The `codex exec` modes (`items`, `oneshot`): one child per turn, the prompt
//! on its stdin, its JSONL output read to the end.

use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::time::Instant;

use super::settings::{Settings, Transport};
use super::spacing::Spacing;
use super::{CodexCodeProvider, SessionAction, StderrRx, TurnPlan, STDERR_CHANNEL_LINES};
use crate::ai::cli_child::{self, StderrTail, StdoutLines};
use crate::ai::{EventStream, Message, ProviderEvent};
use crate::error::{AppError, Result};

/// Build the argument vector of a `codex exec` turn. Pure: no I/O, so the flag
/// set of every session combination is unit-testable, mirroring claude-cli's
/// `build_args`. Both exec transports run the same command; they differ only
/// in when the reply is delivered.
///
/// Flag order is fixed (and asserted by tests) so that changes are visible in
/// diffs, and follows the probe-verified geometry: exec-level flags come
/// first — the `resume` subcommand must come **after** them, because
/// `codex exec resume [OPTIONS] [SESSION_ID] [PROMPT]` rejects exec-level
/// flags placed past it (observed live: `resume tid --json …` fails with
/// "unexpected argument '-s' found", while flags placed on `exec` before the
/// subcommand reach the resumed run). Session shape, `extra_args`, then the
/// stdin marker `-`.
pub(crate) fn build_args(s: &Settings, plan: &TurnPlan) -> Vec<String> {
    let mut a: Vec<String> = vec!["--json".into()];

    a.push("-s".into());
    a.push(s.sandbox.clone());
    for dir in &s.add_dir {
        a.push("--add-dir".into());
        a.push(dir.clone());
    }
    if let Some(policy) = &s.approval_policy {
        a.push("-c".into());
        a.push(format!("approval_policy={policy}"));
    }
    if s.bypass_sandbox_and_approvals {
        a.push("--dangerously-bypass-approvals-and-sandbox".into());
    }
    if let Some(model) = &s.model {
        a.push("-m".into());
        a.push(model.clone());
    }
    if s.skip_git_repo_check {
        a.push("--skip-git-repo-check".into());
    }
    if plan.session == SessionAction::None {
        a.push("--ephemeral".into());
    }
    a.extend(s.extra_args.iter().cloned());

    if let SessionAction::Resume(id) = &plan.session {
        a.push("resume".into());
        a.push(id.clone());
    }

    // The prompt rides stdin (`-`), keeping user text out of argv and out of
    // process listings.
    a.push("-".into());
    a
}

/// Parser state across one turn's JSONL lines.
#[derive(Default)]
pub(crate) struct LineState {
    pub(super) thread: Option<String>,
}

pub(crate) struct LineOutcome {
    pub events: Vec<ProviderEvent>,
    pub turn_done: bool,
}

impl LineOutcome {
    fn empty() -> Self {
        Self {
            events: Vec::new(),
            turn_done: false,
        }
    }
}

/// Map one stdout line of `codex exec --json` to agent-cli events.
///
/// `thread.started` is pinned into the state (the caller carries it to
/// `codex exec resume` on the next turn) and never surfaced to the REPL.
/// Unknown line types (`turn.started`, `turn.completed`, item types a later
/// release adds) and unparsable lines are ignored — the wire shapes are the
/// CLI's implementation detail, as in the claude-cli parser.
pub(crate) fn map_line(line: &str, st: &mut LineState) -> LineOutcome {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return LineOutcome::empty();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(v) => map_value(&v, st),
        Err(e) => {
            // A stray non-JSON line (a warning, a banner) must not kill a turn.
            tracing::debug!(target: "agent_cli::ai::codex_code", error = %e, line = %trimmed, "unparsable line ignored");
            LineOutcome::empty()
        }
    }
}

pub(crate) fn map_value(v: &Value, st: &mut LineState) -> LineOutcome {
    let mut events = Vec::new();
    match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
        // Pin the thread id the moment it appears; the session resumes from
        // it on the next turn. Never surfaced to the REPL.
        "thread.started" => {
            if let Some(id) = v.get("thread_id").and_then(|t| t.as_str()) {
                st.thread = Some(id.to_string());
            }
        }
        "item.completed" => {
            let item = v.get("item").cloned().unwrap_or(Value::Null);
            match item.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                // NEVER converted to ProviderEvent::ToolUse: codex has already
                // executed it, so handing it to the agent loop would run the
                // same command a second time.
                "command_execution" => {
                    tracing::debug!(
                        target: "agent_cli::ai::codex_code",
                        command = item.get("command").and_then(|c| c.as_str()).unwrap_or(""),
                        exit_code = item.get("exit_code").and_then(|c| c.as_i64()).unwrap_or(-1),
                        "tool executed by codex"
                    );
                }
                "agent_message" => {
                    if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                        if !text.is_empty() {
                            events.push(ProviderEvent::Text {
                                delta: text.to_string(),
                            });
                        }
                    }
                }
                "error" => {
                    let msg = item
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("codex reported an error")
                        .to_string();
                    events.push(ProviderEvent::Error { message: msg });
                }
                // Other item types (reasoning, file changes, …) and any type a
                // later CLI release adds: ignored, as claude-cli tolerates
                // unknown line types.
                _ => {}
            }
        }
        // A mid-turn failure (a bad model name, for instance). `turn.failed`
        // ends the turn; the child then exits nonzero, and EOF is handled by
        // the turn driver.
        "turn.failed" => {
            let msg = v
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("codex turn failed");
            events.push(ProviderEvent::Error {
                message: msg.to_string(),
            });
            events.push(ProviderEvent::Done);
            return LineOutcome {
                events,
                turn_done: true,
            };
        }
        // turn.started / turn.completed / anything a later release adds.
        _ => {}
    }
    LineOutcome {
        events,
        turn_done: false,
    }
}

/// The stderr signature of a resume leg whose thread no longer exists
/// (probed: rc=1, empty stdout,
/// `Error: thread/resume: ... no rollout found for thread id ... (code -32600)`).
pub(crate) fn is_resume_not_found(stderr: &str) -> bool {
    stderr.contains("no rollout found for thread id")
}

/// The child's piped ends, plus a background drain of stderr. Every stderr
/// line is forwarded over a channel, so the turn's end can await the drain's
/// completion (stderr EOF) before quoting the tail — `wait()` alone races
/// with the reader, which can still be mid-line when the child's exit status
/// is already known.
struct ChildParts {
    child: Child,
    stdout: StdoutLines,
    stderr_tail: StderrRx,
}

/// Spawn one `codex exec` turn: write the prompt to stdin and close the pipe
/// (`-` reads to EOF — a pipe held open would keep the run waiting for a
/// prompt that never completes, as observed on the probed CLI).
async fn spawn(settings: &Settings, args: &[String], prompt: &str) -> Result<ChildParts> {
    let mut cmd = Command::new(&settings.bin);
    cmd.arg("exec").args(args);
    let mut child = cli_child::spawn_piped(cmd, "codex-cli", settings.bin.display())?;
    {
        let mut stdin = cli_child::take_stdin(&mut child, "codex-cli")?;
        // A BrokenPipe on the prompt write is not a failure of this turn: it
        // means the child stopped reading before the prompt was complete —
        // which is exactly what codex does when it refuses a run before
        // reading its input (the trust gate, a bad flag) or when the process
        // exits early. The turn's own outcome is carried by the exit status
        // and the stderr tail, which the EOF path reads; failing the turn
        // here instead would surface "broken pipe" and hide the real reason.
        match stdin.write_all(prompt.as_bytes()).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                tracing::debug!(target: "agent_cli::ai::codex_code", "child closed stdin before the prompt finished: deferring to its exit status");
            }
            Err(e) => {
                return Err(AppError::provider(
                    "codex-cli",
                    format!("failed to send the prompt: {e}"),
                ));
            }
        }
        // Close: the prompt is complete. Same BrokenPipe tolerance — the pipe
        // closing under us is the child exiting, not a failed send.
        if let Err(e) = stdin.shutdown().await {
            if e.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(AppError::provider(
                    "codex-cli",
                    format!("failed to close the prompt pipe: {e}"),
                ));
            }
        }
    }
    let stdout = cli_child::take_stdout(&mut child, "codex-cli")?;
    let (stderr_tx, stderr_tail) = mpsc::channel(STDERR_CHANNEL_LINES);
    // A full channel drops the newest line, because only the tail is quoted and
    // the reader is already behind. A closed one means that nobody will read
    // further lines.
    cli_child::drain_stderr(&mut child, move |line| {
        !matches!(stderr_tx.try_send(line), Err(TrySendError::Closed(_)))
    });
    Ok(ChildParts {
        child,
        stdout,
        stderr_tail,
    })
}

/// Consume the stderr channel to EOF: the caller reads this only after the
/// child has exited, so the pipe (already closing) drains promptly.
async fn stderr_text(stderr: &mut StderrRx) -> String {
    let mut tail = StderrTail::default();
    while let Some(line) = stderr.recv().await {
        tail.push(line);
    }
    tail.text()
}

impl CodexCodeProvider {
    /// One `codex exec --json` child. `items` passes each text on as it comes;
    /// `oneshot` delivers the last one when the run has succeeded, as
    /// `--output-last-message` would.
    pub(super) async fn exec_turn(&self, messages: &[Message]) -> Result<EventStream<'_>> {
        let oneshot = self.settings.transport == Transport::OneShot;
        let plan = self.plan_for_turn(messages, None).await?;
        let args = build_args(&self.settings, &plan);
        let parts = spawn(&self.settings, &args, &plan.prompt).await?;
        let deadline = Instant::now() + self.settings.turn_timeout;
        let stream = async_stream::stream! {
            let mut parts = parts;
            let mut st = LineState::default();
            let mut spacing = Spacing::new();
            let mut texts = 0usize;
            // The latest message of a one-shot turn.
            let mut reply = String::new();
            // `error` items. Codex also reports with them what does not stop
            // it (an unknown model's metadata, for one), and an error event
            // marks the whole turn as failed. So they wait for its end.
            let mut item_errors: Vec<String> = Vec::new();
            let mut failure: Option<String> = None;
            loop {
                match tokio::time::timeout_at(deadline, parts.stdout.next_line()).await {
                    Err(_) => {
                        // A timed-out child is killed and the thread cleared:
                        // the next turn starts clean rather than resuming a
                        // turn whose state nobody knows.
                        let _ = parts.child.start_kill();
                        let _ = parts.child.wait().await;
                        self.clear_thread().await;
                        failure = Some(self.error(
                            "codex-cli: turn timed out",
                            format!("no result within {:?}", self.settings.turn_timeout),
                        ));
                        break;
                    }
                    Ok(Err(e)) => {
                        self.clear_thread().await;
                        failure = Some(self.error("codex-cli: read failed", e));
                        break;
                    }
                    Ok(Ok(None)) => {
                        let reply = oneshot.then_some(reply.as_str());
                        failure = self.exec_ended(&mut parts, &plan, reply).await;
                        break;
                    }
                    Ok(Ok(Some(line))) => {
                        let outcome = map_line(&line, &mut st);
                        if let Some(tid) = st.thread.take() {
                            self.record_thread(&tid).await;
                        }
                        for ev in outcome.events {
                            match ev {
                                ProviderEvent::Text { delta } if oneshot => reply = delta,
                                // On this wire each text is a whole message.
                                ProviderEvent::Text { delta } => {
                                    texts += 1;
                                    let delta = spacing.text(&texts.to_string(), delta);
                                    yield ProviderEvent::Text { delta };
                                }
                                ProviderEvent::Error { message } if outcome.turn_done => {
                                    failure = Some(message);
                                }
                                ProviderEvent::Error { message } => item_errors.push(message),
                                ProviderEvent::Done => {}
                                ev => yield ev,
                            }
                        }
                        if outcome.turn_done {
                            break;
                        }
                    }
                }
            }
            if oneshot {
                // No thread is kept: every turn sends the whole conversation.
                self.clear_thread().await;
                if failure.is_none() {
                    yield ProviderEvent::Text { delta: reply.trim_end().to_string() };
                }
            }
            match failure {
                // The failure comes first: the first error is taken as the
                // cause of the turn's end.
                Some(message) => {
                    yield ProviderEvent::Error { message };
                    for message in item_errors {
                        yield ProviderEvent::Error { message };
                    }
                }
                None => {
                    for error in item_errors {
                        tracing::warn!(target: "agent_cli::ai::codex_code", %error, "codex reported an error in a turn that completed");
                    }
                }
            }
            yield ProviderEvent::Done;
        };
        Ok(Box::pin(stream))
    }

    /// stdout closed: the turn is over. Codex emits no result line — EOF **is**
    /// the normal end (probed: rc=0 runs end at EOF) — so only a nonzero exit
    /// is the error path. A lost thread (the resume-not-found signature) also
    /// clears the recorded id, letting the next turn re-enter fresh. `reply` is
    /// that of a one-shot turn, which must not be empty. Returns the failure,
    /// if it is one.
    async fn exec_ended(
        &self,
        parts: &mut ChildParts,
        plan: &TurnPlan,
        reply: Option<&str>,
    ) -> Option<String> {
        let status = parts.child.wait().await;
        let stderr = stderr_text(&mut parts.stderr_tail).await;
        // One read of the status: success ends the turn quietly (EOF is
        // codex's normal end), anything else is an error citing the exit state
        // and the stderr tail.
        let (ok, exit_text) = match &status {
            // `ExitStatus`' Display already says "exit code N" (or
            // "signal: ..."), so the message must not add its own "exit" again.
            Ok(s) => (s.success(), s.to_string()),
            Err(e) => (false, format!("wait failed: {e}")),
        };
        let had_thread = matches!(plan.session, SessionAction::Resume(_));
        if had_thread && is_resume_not_found(&stderr) {
            self.clear_thread().await;
        }
        if !ok {
            return Some(self.error(
                "codex-cli: ended without a result",
                format!("{exit_text} {stderr}"),
            ));
        }
        if reply.is_some_and(|r| r.trim().is_empty()) {
            return Some(self.error(
                "codex-cli: no reply",
                format!("codex ended without a message. {stderr}"),
            ));
        }
        // The clean exit is the commit point: the leg was delivered in full, so
        // the watermark may advance and the next resume leg sends only what
        // came after it. A failed turn (timeout, read error, nonzero exit,
        // turn.failed) leaves the watermark untouched.
        self.commit_delivery(plan.delivered, plan.system.clone(), None)
            .await;
        None
    }
}
