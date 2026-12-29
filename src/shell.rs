//! Shell commands typed at the REPL prompt (`!<command>`).
//!
//! Three things live here: the pure classification of a submitted line (which
//! is where the feature's safety rule is decided — only a line the user typed
//! can ever be a command), the runner that spawns the command and streams its
//! output back a line at a time, and the rendering of the text the model is
//! given afterwards.
//!
//! The command's stdio is piped and its stdin is closed: the terminal is never
//! handed over, so raw mode stays on, `Ctrl-C` stays a key rather than a signal
//! that would shut the REPL down, and every line of output goes out through the
//! REPL's own writers — where the wheel scrollback can see it. Interactive and
//! full-screen programs are therefore not what `!` is for.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, Notify};

use crate::config::ShellConfig;

mod job;

pub(crate) use job::{commands_ended, exit, ToolJob};

/// Marker prefixed to the model's copy of the output when the beginning of it
/// had to be dropped.
const TRUNCATED_MARK: &str = "…[earlier output truncated]";

/// What a submitted prompt line is.
///
/// The `!` arm is the whole safety rule: it is reachable only from the input
/// loops, which see what the user typed. A peer's prompt arrives as
/// `AgentInput::PeerPrompt` and never passes through here, so no remote agent —
/// and nothing the model produced — can run a command.
#[derive(Debug, PartialEq, Eq)]
pub enum Line<'a> {
    /// `/…` — a REPL command.
    Command(&'a str),
    /// `!…` — a shell command.
    Shell(&'a str),
    /// Anything else — a prompt for the model.
    Prompt(&'a str),
    /// `!` with nothing after it.
    ShellUsage,
    /// An empty line.
    Empty,
}

/// Classify an already-trimmed submitted line.
///
/// With `shell_enabled` false a `!` line is an ordinary prompt, which is
/// exactly what it was before this feature existed.
pub fn classify_line(line: &str, shell_enabled: bool) -> Line<'_> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Line::Empty;
    }
    if let Some(rest) = trimmed.strip_prefix('/') {
        return Line::Command(rest);
    }
    if shell_enabled {
        if let Some(rest) = trimmed.strip_prefix('!') {
            let cmd = rest.trim();
            return if cmd.is_empty() {
                Line::ShellUsage
            } else {
                Line::Shell(cmd)
            };
        }
    }
    Line::Prompt(trimmed)
}

/// How a command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellStatus {
    Exited(i32),
    TimedOut {
        after_ms: u64,
    },
    Cancelled,
    /// The command could not be started at all.
    Failed(String),
}

impl ShellStatus {
    /// One-line rendering for the model and the log.
    pub fn describe(&self) -> String {
        match self {
            ShellStatus::Exited(code) => format!("exit status: {code}"),
            ShellStatus::TimedOut { after_ms } => {
                format!("timed out after {after_ms} ms and was killed")
            }
            ShellStatus::Cancelled => "cancelled by the user before it finished".to_string(),
            ShellStatus::Failed(e) => format!("could not be started: {e}"),
        }
    }
}

/// A finished command: what was run, how it ended, and as much of its output as
/// the model is allowed to see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOutcome {
    pub command: String,
    pub status: ShellStatus,
    pub output: String,
    /// Output was dropped to fit the cap.
    pub truncated: bool,
}

/// The message appended to the conversation after a command has run.
///
/// One place decides what the model is told, so the wording can be asserted by
/// a test rather than discovered in a transcript.
pub fn context_message(outcome: &ShellOutcome) -> String {
    let mut out = String::with_capacity(outcome.output.len() + 128);
    out.push_str("I ran a shell command in my terminal.\n\n$ ");
    out.push_str(&outcome.command);
    out.push_str("\n\n");
    out.push_str(&outcome.status.describe());
    out.push('\n');
    if outcome.output.trim().is_empty() {
        out.push_str("output: (none)");
    } else {
        out.push_str("output:\n");
        if outcome.truncated {
            out.push_str(TRUNCATED_MARK);
            out.push('\n');
        }
        out.push_str(outcome.output.trim_end());
    }
    out
}

/// Cut `output` to `max_kb` kilobytes, keeping the **tail** — the end of a
/// build log is what carries the error — and reporting whether it had to cut.
/// The cut lands on a character boundary, and on a line boundary when there is
/// one nearby, so the model is never handed half a line of noise.
pub fn cap_output(output: &str, max_kb: u64) -> (String, bool) {
    let max_bytes = (max_kb as usize).saturating_mul(1024);
    if output.len() <= max_bytes {
        return (output.to_string(), false);
    }
    if max_bytes == 0 {
        return (String::new(), true);
    }
    // Keep the last `max_bytes`, moving forward to a character boundary.
    let mut start = output.len() - max_bytes;
    while start < output.len() && !output.is_char_boundary(start) {
        start += 1;
    }
    let tail = &output[start..];
    // Prefer starting at the next line break, as long as that does not throw
    // away most of what was kept.
    let tail = match tail.find('\n') {
        Some(idx) if idx < tail.len() / 4 => &tail[idx + 1..],
        _ => tail,
    };
    (tail.to_string(), true)
}

/// Something a running command produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellLine {
    Out(String),
    Err(String),
    /// The command ended; nothing more will arrive.
    End(ShellStatus),
}

/// A command running in the background of the REPL.
///
/// The lines arrive on a channel so the input loop can print them and still
/// poll for keys: a command never blocks the prompt, which is what makes `Esc`
/// able to cancel it and the timeout able to fire.
pub struct ShellRun {
    rx: mpsc::Receiver<ShellLine>,
    cancel: Arc<Notify>,
    /// Whether a stop has been asked for, so a second request can mean
    /// something else while the command is still on its way out.
    stopping: AtomicBool,
    command: String,
    /// The tail of the output, bounded by the configured cap as it grows, so a
    /// command that prints for an hour cannot grow the process.
    collected: VecDeque<String>,
    collected_bytes: usize,
    max_bytes: usize,
    truncated: bool,
}

impl ShellRun {
    /// Start `command` under `bash -lc`, with stdout and stderr piped and
    /// stdin closed, inheriting agent-cli's working directory and environment —
    /// the same execution model the `bash` tool uses.
    pub fn spawn(command: &str, cfg: &ShellConfig) -> Self {
        let (tx, rx) = mpsc::channel(256);
        let cancel = Arc::new(Notify::new());
        let timeout = Duration::from_millis(cfg.timeout_ms);
        tokio::spawn(run_command(
            command.to_string(),
            timeout,
            tx,
            cancel.clone(),
        ));
        Self {
            rx,
            cancel,
            stopping: AtomicBool::new(false),
            command: command.to_string(),
            collected: VecDeque::new(),
            collected_bytes: 0,
            max_bytes: (cfg.max_output_kb as usize).saturating_mul(1024),
            truncated: false,
        }
    }

    /// The next line the command produced, or `None` once the channel is done.
    pub async fn next(&mut self) -> Option<ShellLine> {
        let line = self.rx.recv().await;
        match &line {
            Some(ShellLine::Out(s)) | Some(ShellLine::Err(s)) => self.record(s),
            _ => {}
        }
        line
    }

    /// Keep the line for the model, dropping from the front to stay inside the
    /// cap. The screen has already been given every line (this is only the
    /// copy the model gets).
    fn record(&mut self, line: &str) {
        if self.max_bytes == 0 {
            self.truncated = true;
            return;
        }
        self.collected_bytes += line.len() + 1;
        self.collected.push_back(line.to_string());
        while self.collected_bytes > self.max_bytes && self.collected.len() > 1 {
            if let Some(dropped) = self.collected.pop_front() {
                self.collected_bytes -= dropped.len() + 1;
                self.truncated = true;
            }
        }
    }

    /// Ask the command to stop: the runner terminates it, then kills it if it
    /// does not go, and ends with [`ShellStatus::Cancelled`].
    ///
    /// `notify_one` keeps the request when the runner is not waiting for it at
    /// this instant (it may be handing over a line), so one request is enough.
    pub fn cancel(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.cancel.notify_one();
    }

    /// Whether [`Self::cancel`] has been called.
    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Everything the model is told about this command.
    pub fn finish(self, status: ShellStatus) -> ShellOutcome {
        let joined = self
            .collected
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        // The ring already bounds this; the cap is applied again so the
        // contract holds exactly, whatever the ring's line granularity did.
        let (output, cut) = cap_output(&joined, (self.max_bytes / 1024) as u64);
        ShellOutcome {
            command: self.command,
            status,
            output,
            truncated: self.truncated || cut,
        }
    }
}

/// Run the command, forwarding each line as it arrives, and end with exactly
/// one [`ShellLine::End`].
async fn run_command(
    command: String,
    timeout: Duration,
    tx: mpsc::Sender<ShellLine>,
    cancel: Arc<Notify>,
) {
    let mut cmd = Command::new("bash");
    cmd.arg("-lc")
        .arg(&command)
        // Closed stdin: the terminal is in raw mode and belongs to the REPL, so
        // a command that reads stdin must get EOF rather than the user's keys.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    own_group(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx
                .send(ShellLine::End(ShellStatus::Failed(e.to_string())))
                .await;
            return;
        }
    };

    let mut out = BufReader::new(child.stdout.take().expect("piped"));
    let mut err = BufReader::new(child.stderr.take().expect("piped"));
    let (mut out_begun, mut err_begun) = (Vec::new(), Vec::new());
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut out_done = false;
    let mut err_done = false;

    let status = loop {
        tokio::select! {
            biased;
            _ = cancel.notified() => {
                terminate(&mut child).await;
                break ShellStatus::Cancelled;
            }
            // The REPL dropped the run (shutdown, or the prompt moved on):
            // stop the command rather than leaving it behind.
            _ = tx.closed() => {
                terminate(&mut child).await;
                break ShellStatus::Cancelled;
            }
            _ = &mut deadline => {
                terminate(&mut child).await;
                break ShellStatus::TimedOut { after_ms: timeout.as_millis() as u64 };
            }
            line = next_line(&mut out, &mut out_begun), if !out_done => match line {
                Ok(Some(l)) => { if tx.send(ShellLine::Out(l)).await.is_err() { break ShellStatus::Cancelled; } }
                _ => out_done = true,
            },
            line = next_line(&mut err, &mut err_begun), if !err_done => match line {
                Ok(Some(l)) => { if tx.send(ShellLine::Err(l)).await.is_err() { break ShellStatus::Cancelled; } }
                _ => err_done = true,
            },
            // Both pipes are at EOF, so the command has written everything it
            // is going to: now it is safe to wait for the exit status.
            res = child.wait(), if out_done && err_done => {
                break match res {
                    Ok(st) => ShellStatus::Exited(st.code().unwrap_or(-1)),
                    Err(e) => ShellStatus::Failed(e.to_string()),
                };
            }
        }
    };
    let _ = tx.send(ShellLine::End(status)).await;
}

/// The next line, without its end, or `None` after the last one. What is not
/// UTF-8 in it is replaced. `begun` keeps the part that was read when this
/// future is dropped.
pub(crate) async fn next_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    begun: &mut Vec<u8>,
) -> std::io::Result<Option<String>> {
    reader.read_until(b'\n', begun).await?;
    if begun.is_empty() {
        return Ok(None);
    }
    let line = std::mem::take(begun);
    let line = match line.strip_suffix(b"\n") {
        Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
        None => &line,
    };
    Ok(Some(String::from_utf8_lossy(line).into_owned()))
}

/// Give the command its own process group, so that ending it can signal the
/// whole job. `bash -lc` usually forks for the command rather than exec'ing it,
/// and signalling only the shell would leave the real work orphaned and running.
pub(crate) fn own_group(cmd: &mut Command) {
    unsafe {
        cmd.pre_exec(|| {
            // Failure here is not fatal: the group simply stays agent-cli's, and
            // `terminate` looks for the job's processes one by one.
            libc::setpgid(0, 0);
            Ok(())
        });
    }
}

/// `command` as the model's tools run it, with its output piped. [`ToolJob`]
/// starts it and sees to its end.
///
/// It stays in the group of agent-cli, so that a signal to that group ends it
/// too: `Ctrl-C` at a terminal, or `timeout` and the like around agent-cli.
fn tool_command(command: &str) -> Command {
    let mut cmd = Command::new("bash");
    cmd.arg("-lc")
        .arg(command)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// SIGTERM the whole job, then SIGKILL what is left a moment later, so a
/// cancelled command cannot outlive the prompt it was typed at.
///
/// The signal goes to the process *group* (`kill(-pgid)`): the shell forks for
/// the command it was given, so signalling the shell alone would leave the real
/// work running with no parent. A job without a group of its own is signalled
/// process by process instead; what has lost its parent by then is missed.
pub(crate) async fn terminate(child: &mut tokio::process::Child) {
    let pid = child.id().map(|p| p as libc::pid_t);
    let own_group = unsafe { libc::getpgrp() };
    let shares_group = |pid: libc::pid_t| unsafe { libc::getpgid(pid) } == own_group;
    let started = match pid {
        Some(pid) if shares_group(pid) => job::descendants(pid),
        _ => Vec::new(),
    };
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
            libc::kill(pid, libc::SIGTERM);
        }
    }
    for process in &started {
        process.signal(libc::SIGTERM);
    }
    if tokio::time::timeout(Duration::from_millis(300), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
    if let Some(pid) = pid {
        // Whatever the shell left behind goes too.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    for process in &started {
        process.signal(libc::SIGKILL);
    }
}

#[cfg(test)]
#[path = "../tests/unit/shell.rs"]
mod tests;
