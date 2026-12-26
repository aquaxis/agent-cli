//! Helpers shared by the backends that drive a local CLI as a child process
//! (`claude-cli`, `codex-cli`): executable resolution, config-enum parsing, the
//! start of the child, its stderr, the time limit of a turn, and the wait for the
//! results of hosted calls.
//!
//! How a child ends is not shared: one that served its single turn is waited
//! for, a resident one is killed, and each program says differently that a turn
//! is over.

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::task::Poll;
use std::time::Duration;

use tokio::io::BufReader;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::ai::HostedResult;
use crate::error::{AppError, Result};
use crate::shell::next_line;

/// Lines of a child's stderr retained for error messages.
const STDERR_TAIL_LINES: usize = 20;

/// Parse an optional `[provider.<provider>] <key>` string against `table`
/// (case-insensitive, trimmed). `None` yields `default`; an unknown value is a
/// provider error listing the accepted spellings.
pub(crate) fn parse_enum<T: Copy>(
    provider: &'static str,
    key: &str,
    value: Option<&str>,
    table: &[(&str, T)],
    default: T,
) -> Result<T> {
    let Some(raw) = value else { return Ok(default) };
    let needle = raw.trim().to_ascii_lowercase();
    if let Some((_, v)) = table.iter().find(|(name, _)| *name == needle) {
        return Ok(*v);
    }
    let accepted = table
        .iter()
        .map(|(name, _)| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(" | ");
    Err(AppError::provider(
        provider,
        format!("[provider.{provider}] {key}: unknown value \"{raw}\" (accepted: {accepted})"),
    ))
}

/// Resolve the configured executable: used as-is when it looks like a path,
/// otherwise searched on `PATH`. `product` names the tool in the not-found
/// message ("Claude Code") and `install` is its remediation lead-in
/// ("Install Claude Code").
pub(crate) fn resolve_bin(
    raw: &str,
    provider: &'static str,
    product: &str,
    install: &str,
) -> Result<PathBuf> {
    let not_found = || {
        AppError::provider(
            provider,
            format!(
                "{product} executable not found: \"{raw}\".\n  \
                 {install}, or set [provider.{provider}] bin to its full path."
            ),
        )
    };
    let expanded = shellexpand::tilde(raw).to_string();
    let candidate = Path::new(&expanded);
    if expanded.contains(std::path::MAIN_SEPARATOR) {
        return is_executable(candidate)
            .then(|| candidate.to_path_buf())
            .ok_or_else(not_found);
    }
    let paths = std::env::var_os("PATH").ok_or_else(not_found)?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(&expanded))
        .find(|p| is_executable(p))
        .ok_or_else(not_found)
}

fn is_executable(p: &Path) -> bool {
    if !p.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The output of a child, line by line.
pub(crate) struct StdoutLines {
    stdout: BufReader<ChildStdout>,
    begun: Vec<u8>,
}

impl StdoutLines {
    /// Dropping this future loses nothing.
    pub(crate) async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        next_line(&mut self.stdout, &mut self.begun).await
    }
}

/// Start `cmd` with its three standard streams piped. `what` names it in the
/// error.
pub(crate) fn spawn_piped(
    mut cmd: Command,
    provider: &'static str,
    what: impl fmt::Display,
) -> Result<Child> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Guarantees no orphan survives agent-cli exiting or the provider
        // being dropped mid-turn.
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| AppError::provider(provider, format!("failed to spawn {what}: {e}")))
}

pub(crate) fn take_stdin(child: &mut Child, provider: &'static str) -> Result<ChildStdin> {
    child
        .stdin
        .take()
        .ok_or_else(|| AppError::provider(provider, "child stdin unavailable"))
}

pub(crate) fn take_stdout(child: &mut Child, provider: &'static str) -> Result<StdoutLines> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::provider(provider, "child stdout unavailable"))?;
    Ok(StdoutLines {
        stdout: BufReader::new(stdout),
        begun: Vec::new(),
    })
}

/// Hand every line of the child's stderr to `each`, in a task of its own, until
/// the end or until `each` returns false. Drained continuously: an undrained
/// pipe would block the child once the buffer fills.
pub(crate) fn drain_stderr(
    child: &mut Child,
    mut each: impl FnMut(String) -> bool + Send + 'static,
) -> Option<JoinHandle<()>> {
    let stderr = child.stderr.take()?;
    Some(tokio::spawn(async move {
        let (mut stderr, mut begun) = (BufReader::new(stderr), Vec::new());
        while let Ok(Some(line)) = next_line(&mut stderr, &mut begun).await {
            if !each(line) {
                break;
            }
        }
    }))
}

/// The last lines of a child's stderr: errors quote the tail, not the whole
/// stream.
#[derive(Default)]
pub(crate) struct StderrTail(VecDeque<String>);

impl StderrTail {
    pub(crate) fn push(&mut self, line: String) {
        if self.0.len() == STDERR_TAIL_LINES {
            self.0.pop_front();
        }
        self.0.push_back(line);
    }

    pub(crate) fn text(&self) -> String {
        self.0.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

/// The first of the `open` hosted calls that is settled, with its index; `None`
/// for its result when it was not run. Never ends when there are none.
pub(crate) async fn first_reply<T>(
    open: &mut [T],
    reply: impl Fn(&mut T) -> &mut oneshot::Receiver<HostedResult>,
) -> (usize, Option<HostedResult>) {
    std::future::poll_fn(|cx| {
        for (at, call) in open.iter_mut().enumerate() {
            if let Poll::Ready(result) = Pin::new(reply(call)).poll(cx) {
                return Poll::Ready((at, result.ok()));
            }
        }
        Poll::Pending
    })
    .await
}

/// The time limit of a turn. It stands still while a hosted call is open: a
/// question may wait for the user longer than any turn is allowed to take.
pub(crate) struct TurnClock {
    deadline: Instant,
    /// What was left when the clock was stopped.
    left: Option<Duration>,
}

impl TurnClock {
    pub(crate) fn start(limit: Duration) -> Self {
        Self {
            deadline: Instant::now() + limit,
            left: None,
        }
    }

    pub(crate) fn stop(&mut self) {
        if self.left.is_none() {
            self.left = Some(self.deadline.saturating_duration_since(Instant::now()));
        }
    }

    pub(crate) fn go_on(&mut self) {
        if let Some(left) = self.left.take() {
            self.deadline = Instant::now() + left;
        }
    }

    /// The deadline as of now; far away while the clock stands.
    pub(crate) fn deadline(&self) -> Instant {
        match self.left {
            Some(_) => Instant::now() + Duration::from_secs(365 * 24 * 60 * 60),
            None => self.deadline,
        }
    }

    /// Ends when the time is up.
    pub(crate) async fn expired(&self) {
        tokio::time::sleep_until(self.deadline()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child that gets nothing but its output read.
    fn child(script: &str) -> Child {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        spawn_piped(cmd, "test", "sh").unwrap()
    }

    #[tokio::test]
    async fn a_line_that_is_not_utf8_does_not_end_the_output() {
        let mut child = child("printf 'a\\n\\377b\\nc\\n'; printf 'a\\n\\377b\\nc\\n' >&2");
        let (tx, mut errors) = tokio::sync::mpsc::unbounded_channel();
        drain_stderr(&mut child, move |line| tx.send(line).is_ok()).unwrap();
        let mut stdout = take_stdout(&mut child, "test").unwrap();
        for expected in ["a", "\u{fffd}b", "c"] {
            assert_eq!(errors.recv().await.as_deref(), Some(expected));
            let line = stdout.next_line().await.unwrap();
            assert_eq!(line.as_deref(), Some(expected));
        }
        assert_eq!(errors.recv().await, None);
        assert_eq!(stdout.next_line().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_line_that_was_read_in_part_is_not_lost() {
        let mut child = child("printf half; read -r go; echo ' and half'");
        let mut stdout = take_stdout(&mut child, "test").unwrap();
        let limit = Duration::from_millis(300);
        let read = tokio::time::timeout(limit, stdout.next_line()).await;
        assert!(read.is_err(), "the line has not ended");
        drop(child.stdin.take());
        let line = stdout.next_line().await.unwrap();
        assert_eq!(line.as_deref(), Some("half and half"));
    }
}
