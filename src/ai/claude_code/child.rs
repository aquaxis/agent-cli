//! The `claude` child: its start, the single writer of its stdin, and its end.

use std::process::ExitStatus;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::settings::Settings;
use crate::ai::cli_child::{self, StderrTail, StdoutLines};
use crate::ai::hosted::{Control, Offer, SeenCalls};
use crate::error::Result;

/// How long a child that served its one turn may take to end by itself once
/// its stdin is closed (it still saves the session), before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(3);
/// How long to wait for the rest of an ended child's stderr.
const STDERR_GRACE: Duration = Duration::from_secs(1);
/// What the resident child wrote since the last turn is read before the next
/// prompt is sent: until nothing has come for `SETTLE_QUIET`, and no longer
/// than `SETTLE_LIMIT`.
const SETTLE_QUIET: Duration = Duration::from_millis(50);
const SETTLE_LIMIT: Duration = Duration::from_millis(500);

/// The only writer of a child's stdin, which prompts and answers share. It is a
/// task of its own, so that nobody who reads the child's output ever waits for
/// the child to read, and a line is never cut off by the end of a turn.
pub(super) struct Input {
    lines: Option<mpsc::UnboundedSender<String>>,
    task: JoinHandle<std::io::Result<()>>,
}

impl Input {
    fn new(mut stdin: ChildStdin) -> Self {
        let (lines, mut queue) = mpsc::unbounded_channel::<String>();
        let task = tokio::spawn(async move {
            while let Some(mut line) = queue.recv().await {
                line.push('\n');
                stdin.write_all(line.as_bytes()).await?;
                stdin.flush().await?;
            }
            Ok(())
        });
        Self {
            lines: Some(lines),
            task,
        }
    }

    /// Queue one line. A child that no longer reads is noticed by its output.
    pub(super) fn send(&self, line: String) {
        if let Some(lines) = &self.lines {
            let _ = lines.send(line);
        }
    }

    /// End the child's stdin after the lines queued so far.
    fn close(&mut self) {
        self.lines = None;
    }

    /// Why writing failed, if it did. For a child that has ended.
    async fn error(&mut self) -> Option<std::io::Error> {
        self.close();
        match tokio::time::timeout(STDERR_GRACE, &mut self.task).await {
            Ok(Ok(Err(e))) => Some(e),
            _ => None,
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The child's piped ends, plus a background drain of stderr.
pub(super) struct ChildParts {
    pub(super) child: Child,
    pub(super) input: Input,
    pub(super) stdout: StdoutLines,
    stderr_tail: Arc<StdMutex<StderrTail>>,
    stderr_task: Option<JoinHandle<()>>,
    pub(super) seen: SeenCalls,
}

pub(super) fn spawn(settings: &Settings, args: &[String]) -> Result<ChildParts> {
    let mut cmd = Command::new(&settings.bin);
    cmd.args(args);
    let mut child = cli_child::spawn_piped(cmd, "claude-cli", settings.bin.display())?;
    let stdin = cli_child::take_stdin(&mut child, "claude-cli")?;
    let stdout = cli_child::take_stdout(&mut child, "claude-cli")?;
    let stderr_tail = Arc::new(StdMutex::new(StderrTail::default()));
    let tail = Arc::clone(&stderr_tail);
    let stderr_task = cli_child::drain_stderr(&mut child, move |line| {
        if let Ok(mut tail) = tail.lock() {
            tail.push(line);
        }
        true
    });
    Ok(ChildParts {
        child,
        input: Input::new(stdin),
        stdout,
        stderr_tail,
        stderr_task,
        seen: SeenCalls::default(),
    })
}

impl ChildParts {
    /// Close the child's stdin, wait for it to end by itself, and kill it after
    /// [`EXIT_GRACE`]. Its remaining output is read and dropped, because a full
    /// pipe would keep it from ending.
    pub(super) async fn finish(&mut self) -> Option<ExitStatus> {
        self.input.close();
        let (child, stdout) = (&mut self.child, &mut self.stdout);
        let ended = tokio::time::timeout(EXIT_GRACE, async {
            let drained = async {
                while let Ok(Some(_)) = stdout.next_line().await {}
                std::future::pending::<()>().await
            };
            tokio::select! {
                status = child.wait() => status.ok(),
                _ = drained => None,
            }
        })
        .await;
        if ended.is_err() {
            let _ = self.child.start_kill();
        }
        ended.ok().flatten()
    }

    /// Everything known about why the child's output ended without a result.
    pub(super) async fn ending(&mut self, stray: Option<&str>) -> String {
        let status = self.finish().await;
        if let Some(task) = self.stderr_task.take() {
            let _ = tokio::time::timeout(STDERR_GRACE, task).await;
        }
        let mut detail = format!(
            "{} {}",
            status
                .map(|s| s.to_string())
                .unwrap_or_else(|| "exit status unknown".into()),
            self.stderr_tail
                .lock()
                .map(|tail| tail.text())
                .unwrap_or_default()
        );
        if let Some(stray) = stray {
            detail.push_str(&format!("\n  could not parse: {stray}"));
        }
        if let Some(e) = self.input.error().await {
            detail.push_str(&format!("\n  sending the prompt failed: {e}"));
        }
        detail
    }

    /// Read what the resident child wrote while no turn ran. Requests are
    /// answered; the rest belongs to no turn and must not reach the next one,
    /// least of all a `result` line, which would end it.
    ///
    /// A gap remains. A call says neither which turn nor which prompt it belongs
    /// to, so one that work of an earlier turn (a background task, say) makes
    /// after this look is taken for a call of the new turn and runs in it, under
    /// the same rules and questions as any other. Nothing Claude Code documents
    /// tells the two apart: its lines do not say when it has taken up the
    /// prompt, and even then such work would go on beside the new turn.
    pub(super) async fn settle(&mut self, offer: &Offer) {
        let limit = Instant::now() + SETTLE_LIMIT;
        while Instant::now() < limit {
            let next = tokio::time::timeout(SETTLE_QUIET, self.stdout.next_line()).await;
            let Ok(Ok(Some(line))) = next else { return };
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            match offer.claude_line(&v) {
                Some(
                    Control::Answer(answer)
                    | Control::Cancel {
                        answer: Some(answer),
                        ..
                    },
                ) => self.input.send(answer),
                Some(Control::Call(call)) => self
                    .input
                    .send(call.answer("not run: no turn of agent-cli was running", true)),
                Some(Control::Cancel { .. } | Control::Unanswerable) => {}
                None if v.get("type").and_then(Value::as_str) == Some("result") => {
                    tracing::warn!(target: "agent_cli::ai::claude_code", "Claude Code ended a turn of its own between two turns; what it said there is not shown");
                }
                None => {}
            }
        }
    }
}
