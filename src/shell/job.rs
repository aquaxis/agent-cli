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
mod tests {
    use super::*;

    async fn wait(ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }

    #[tokio::test]
    async fn a_dropped_command_is_ended_even_without_a_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let late = dir.path().join("late");
        let path = late.display();
        let command = format!("(sleep 1; touch {path}) & bash -c 'sleep 1; touch {path}'; true");
        let on_another_runtime = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let job = {
                let _inside = runtime.enter();
                ToolJob::spawn(&command).unwrap()
            };
            std::thread::sleep(Duration::from_millis(300));
            drop(runtime);
            drop(job);
        });
        on_another_runtime.join().unwrap();
        wait(1_500).await;
        assert!(!late.exists(), "went on running");
    }

    #[tokio::test]
    async fn a_command_is_asked_first_and_killed_if_it_does_not_listen() {
        let dir = tempfile::tempdir().unwrap();
        let (said, late) = (dir.path().join("said"), dir.path().join("late"));
        let command = format!(
            "(trap '' TERM; sleep 1; sleep 1; touch {}) & \
             trap 'echo bye; touch {}; exit' TERM; while :; do sleep 0.05; done",
            late.display(),
            said.display()
        );
        let job = ToolJob::spawn(&command).unwrap();
        wait(500).await;
        let begun = Instant::now();
        job.end().await;
        assert!(begun.elapsed() < Duration::from_secs(1));
        assert!(said.exists(), "it could not say goodbye");
        wait(2_000).await;
        assert!(!late.exists(), "went on running");
    }

    #[tokio::test]
    async fn a_command_may_start_something_to_clean_up() {
        let dir = tempfile::tempdir().unwrap();
        let clean = dir.path().join("clean");
        let command = format!(
            "trap 'sleep 0.1 && touch {}; exit' TERM; while :; do sleep 0.05; done",
            clean.display()
        );
        let job = ToolJob::spawn(&command).unwrap();
        wait(500).await;
        job.end().await;
        assert!(clean.exists(), "its helper was ended");
    }

    #[tokio::test]
    async fn a_background_job_of_a_finished_command_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let late = dir.path().join("late");
        let command = format!("(sleep 0.5; touch {}) >/dev/null 2>&1 &", late.display());
        let mut job = ToolJob::spawn(&command).unwrap();
        job.child.wait().await.unwrap();
        job.finished();
        wait(1_000).await;
        assert!(late.exists());
    }

    /// As a server that a client in the command has handed its output to.
    #[tokio::test]
    async fn a_stranger_with_the_output_pipe_is_left_alone() {
        let job = ToolJob::spawn("sleep 30").unwrap();
        let output = format!("/proc/{}/fd/1", job.child.id().unwrap());
        let output = std::fs::OpenOptions::new().write(true).open(output);
        let mut stranger = std::process::Command::new("sleep")
            .arg("30")
            .stdout(output.unwrap())
            .spawn()
            .unwrap();
        wait(200).await;
        job.end().await;
        wait(100).await;
        assert!(stranger.try_wait().unwrap().is_none(), "it was ended");
        stranger.kill().unwrap();
        stranger.wait().unwrap();
    }

    #[test]
    fn a_later_process_with_the_same_pid_is_not_signalled() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let (process, parent) = look_at(child.id() as libc::pid_t).unwrap();
        assert_eq!(parent, std::process::id() as libc::pid_t);
        let earlier = Process {
            start: process.start - 1,
            ..process
        };
        earlier.signal(libc::SIGKILL);
        std::thread::sleep(Duration::from_millis(100));
        assert!(child.try_wait().unwrap().is_none(), "it was ended");
        process.signal(libc::SIGKILL);
        child.wait().unwrap();
        assert_eq!(look_at(process.pid), None);
    }
}
