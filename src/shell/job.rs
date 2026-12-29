//! A command of the `bash` and `monitor` tools with everything it started, and
//! how that is ended.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::process::Child;
use tokio::sync::oneshot;

use super::tool_command;

/// Set for every tool command, to a value of its own, and inherited by what the
/// command starts. Holding the output pipe alone proves nothing: programs like
/// `tmux` and `ssh` hand their output on to a server that was there before.
const ENV_COMMAND: &str = "AGENT_CLI_COMMAND";

/// How long a command may take to end after SIGTERM.
const GRACE: Duration = Duration::from_millis(300);
/// When the attempt is given up, for a process that not even SIGKILL ends.
const LIMIT: Duration = Duration::from_millis(600);
const STEP: Duration = Duration::from_millis(20);

/// The number of commands that are being ended.
static ENDING: AtomicUsize = AtomicUsize::new(0);

/// Wait until the commands that are being ended are gone, within limits.
pub(crate) async fn commands_ended() {
    let begun = Instant::now();
    while ENDING.load(Ordering::SeqCst) > 0 && begun.elapsed() < LIMIT * 2 {
        tokio::time::sleep(STEP).await;
    }
}

/// Exit after the same wait.
pub(crate) fn exit(code: i32) -> ! {
    let begun = Instant::now();
    while ENDING.load(Ordering::SeqCst) > 0 && begun.elapsed() < LIMIT * 2 {
        std::thread::sleep(STEP);
    }
    std::process::exit(code)
}

/// A running tool command. Dropped before it has [`finished`](Self::finished),
/// it is ended with everything it started. A thread does that, so it needs
/// neither the task that ran the command nor the runtime.
pub(crate) struct ToolJob {
    pub(crate) child: Child,
    /// What it takes to end the command, until it is over.
    job: Option<Job>,
}

impl ToolJob {
    pub(crate) fn spawn(command: &str) -> std::io::Result<Self> {
        let id = ulid::Ulid::new().to_string();
        let child = tool_command(command).env(ENV_COMMAND, &id).spawn()?;
        let stdout = child.stdout.as_ref().map(AsFd::as_fd);
        let stderr = child.stderr.as_ref().map(AsFd::as_fd);
        let outputs = [stdout, stderr].into_iter().flatten().filter_map(|pipe| {
            let pipe = pipe.try_clone_to_owned().ok()?;
            let name = std::fs::read_link(format!("/proc/self/fd/{}", pipe.as_raw_fd())).ok()?;
            Some((pipe, name))
        });
        let job = Job {
            shell: None,
            mark: format!("{ENV_COMMAND}={id}"),
            outputs: outputs.collect(),
        };
        Ok(Self {
            child,
            job: Some(job),
        })
    }

    /// The command is over. What it left in the background goes on.
    pub(crate) fn finished(mut self) {
        self.job = None;
    }

    /// End the command and wait until it is gone.
    pub(crate) async fn end(mut self) {
        if let Some(gone) = self.start_ending() {
            let _ = gone.await;
        }
    }

    fn start_ending(&mut self) -> Option<oneshot::Receiver<()>> {
        let mut job = self.job.take()?;
        // Nobody has waited for the shell yet, so the pid is still its own.
        let shell = self.child.id().and_then(|pid| look_at(pid as libc::pid_t));
        job.shell = shell.map(|(shell, _)| shell);
        let (tx, gone) = oneshot::channel();
        ENDING.fetch_add(1, Ordering::SeqCst);
        let job = Arc::new(job);
        let work = {
            let job = job.clone();
            move || {
                job.end();
                ENDING.fetch_sub(1, Ordering::SeqCst);
                let _ = tx.send(());
            }
        };
        let thread = std::thread::Builder::new().name("end-command".to_string());
        if thread.spawn(work).is_err() {
            job.end();
            ENDING.fetch_sub(1, Ordering::SeqCst);
        }
        Some(gone)
    }
}

impl Drop for ToolJob {
    fn drop(&mut self) {
        self.start_ending();
    }
}

struct Job {
    /// The shell, if it had not been waited for.
    shell: Option<Process>,
    /// The entry of [`ENV_COMMAND`] in the environment.
    mark: String,
    /// The pipes for the output, with the name `/proc` gives both of their ends.
    /// They stay open, or a command that says goodbye would die of SIGPIPE.
    outputs: Vec<(OwnedFd, PathBuf)>,
}

impl Job {
    /// SIGTERM to every process of the command, SIGKILL to what is left later. What
    /// starts in between is not asked to end: it may be cleaning up.
    fn end(&self) {
        let shell: Vec<Process> = self.shell.into_iter().collect();
        let mut left = self.processes(&shell);
        for process in &left {
            process.signal(libc::SIGTERM);
        }
        // Counted from here, as looking takes time when there are many processes.
        let asked = Instant::now();
        while !left.is_empty() && asked.elapsed() < LIMIT {
            std::thread::sleep(STEP);
            left = self.processes(&left);
            if asked.elapsed() >= GRACE {
                for process in &left {
                    process.signal(libc::SIGKILL);
                }
            }
        }
    }

    /// Those of `known` that still run, those that lost their parent but hold
    /// the output, and what all of them started.
    fn processes(&self, known: &[Process]) -> Vec<Process> {
        let all = running();
        let mut found: Vec<Process> = all
            .iter()
            .map(|(process, _)| *process)
            .filter(|process| known.contains(process) || self.holds_output(process.pid))
            .collect();
        add_descendants(&mut found, &all);
        found
    }

    fn holds_output(&self, pid: libc::pid_t) -> bool {
        let environment = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        let mut entries = environment.split(|byte| *byte == 0);
        if !entries.any(|entry| entry == self.mark.as_bytes()) {
            return false;
        }
        let open = std::fs::read_dir(format!("/proc/{pid}/fd"));
        open.into_iter().flatten().flatten().any(|fd| {
            let file = std::fs::read_link(fd.path()).unwrap_or_default();
            self.outputs.iter().any(|(_, name)| *name == file)
        })
    }
}

/// A process. The time of its start tells it from a later one with its pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Process {
    pid: libc::pid_t,
    start: u64,
}

impl Process {
    pub(super) fn signal(self, signal: libc::c_int) {
        if look_at(self.pid).is_some_and(|(now, _)| now == self) {
            // Safety: plain kill(2).
            unsafe { libc::kill(self.pid, signal) };
        }
    }
}

/// The process `pid` and its parent; `None` if it has ended.
fn look_at(pid: libc::pid_t) -> Option<(Process, libc::pid_t)> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let stat = String::from_utf8_lossy(&stat);
    // `pid (name) state ppid …`; the name may hold anything.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    if matches!(*fields.first()?, "Z" | "X") {
        return None;
    }
    let start = fields.get(19)?.parse().ok()?;
    Some((Process { pid, start }, fields.get(1)?.parse().ok()?))
}

/// Every process with its parent.
fn running() -> Vec<(Process, libc::pid_t)> {
    let entries = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    entries
        .filter_map(|entry| look_at(entry.file_name().to_str()?.parse().ok()?))
        .collect()
}

/// Add what the processes in `found` started, and what those started.
fn add_descendants(found: &mut Vec<Process>, all: &[(Process, libc::pid_t)]) {
    let mut next = 0;
    while let Some(parent) = found.get(next).map(|process| process.pid) {
        for (child, _) in all.iter().filter(|(_, of)| *of == parent) {
            if !found.contains(child) {
                found.push(*child);
            }
        }
        next += 1;
    }
}

/// The processes `pid` started, and those they started, parents first.
pub(super) fn descendants(pid: libc::pid_t) -> Vec<Process> {
    let Some((process, _)) = look_at(pid) else {
        return Vec::new();
    };
    let mut found = vec![process];
    add_descendants(&mut found, &running());
    found.split_off(1)
}

#[cfg(test)]
#[path = "../../tests/unit/shell/job.rs"]
mod tests;
