//! The sub-agent's side of its connection to the main agent
//! (`serve --sub-agent`): prompts, cancellations and approvals come over it,
//! and the process lives no longer than it.

use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;

use super::*;
use crate::agent::Verdict;
use crate::error::AppError;
use crate::ipc::link::{self, Link, ToMain, ToSub};

/// How long the last messages may take to leave before the process ends.
const FLUSH_LIMIT: Duration = Duration::from_secs(1);

/// What [`serve`] needs of the connection.
pub(super) struct MainLink {
    pub(super) tx: mpsc::UnboundedSender<ToMain>,
    pub(super) rx: mpsc::UnboundedReceiver<ToSub>,
}

/// Run as the sub-agent of the process at the other end of stdin.
///
/// Without that connection it does not start at all. Falling back to a plain
/// `serve` would mean an agent that approves every tool call by itself.
pub async fn run_sub_agent(config_files: &[PathBuf], args: RunArgs) -> Result<()> {
    let stream = take_stdin()?;
    end_after_main(&stream)?;
    let Link { tx, rx, writer } = link::open::<ToMain, ToSub>(stream)?;
    let main = MainLink { tx: tx.clone(), rx };
    let served = async {
        let source = config::resolve_path(config_files)?;
        let config = config::load(&source)?;
        serve(config, source, args, Some(main)).await
    }
    .await;
    // `serve` fails only before it has said `Hello`. Nobody sees the stderr of
    // a detached process, so the reason has to travel this way.
    if let Err(e) = &served {
        let _ = tx.send(ToMain::StartFailed {
            message: e.to_string(),
        });
    }
    drop(tx);
    let _ = tokio::time::timeout(FLUSH_LIMIT, writer).await;
    served
}

/// Move the connection off fd 0 and leave `/dev/null` there.
///
/// This has to come before any child process exists. `bash` and `monitor` pass
/// their stdin on, so a command could otherwise read the connection, or write
/// to it as if it were this agent. The new descriptor is close-on-exec.
fn take_stdin() -> Result<UnixStream> {
    let stdin = std::io::stdin().as_fd().try_clone_to_owned()?;
    let null = std::fs::File::open("/dev/null")?;
    // Safety: dup2(2) between two descriptors that are open.
    if unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let stream = UnixStream::from(stdin);
    if stream.peer_addr().is_err() {
        return Err(AppError::Other(
            "--sub-agent is for agent-cli itself: stdin has to be the connection to a main agent"
                .to_string(),
        ));
    }
    Ok(stream)
}

/// Carry the main agent's messages to the agent and its questions back, until
/// the connection is lost; then make the agent stop and the process end.
pub(super) async fn follow_main(
    link: MainLink,
    input_tx: mpsc::Sender<AgentInput>,
    mut approval_rx: mpsc::Receiver<ApprovalRequest>,
    cancel: Arc<CancelToken>,
    shutdown_tx: watch::Sender<bool>,
) {
    let MainLink { tx, mut rx } = link;
    let mut job = None;
    // Counts the prompts as the agent does, which is how a cancellation names
    // the turn it is meant for, started or not.
    let mut turn = 0usize;
    let mut requests = 0u64;
    let mut open: Option<(u64, oneshot::Sender<Verdict>)> = None;
    loop {
        tokio::select! {
            biased;
            message = rx.recv() => match message {
                Some(ToSub::Run { job: next, text }) => {
                    job = Some(next);
                    turn += 1;
                    // Prompts come one at a time, so a full queue is no reason
                    // to wait: the other end is not what it should be.
                    if input_tx.try_send(AgentInput::Assigned { job: next, text }).is_err() {
                        break;
                    }
                }
                Some(ToSub::Cancel { job: which }) => {
                    if job == Some(which) {
                        cancel.cancel_own(turn);
                    }
                }
                Some(ToSub::Answer { request, approved }) => {
                    if let Some((_, response)) = open.take_if(|(number, _)| *number == request) {
                        let _ = response.send(if approved { Verdict::Yes } else { Verdict::No });
                    }
                }
                None => break,
            },
            Some(asked) = approval_rx.recv() => {
                requests += 1;
                let question = ToMain::Ask {
                    request: requests,
                    job: job.unwrap_or_default(),
                    tool: asked.tool_name,
                    args: asked.args,
                };
                // Unsent, it is dropped here, and that is a "no".
                if tx.send(question).is_ok() {
                    open = Some((requests, asked.response));
                }
            }
        }
    }
    tracing::info!("the connection to the main agent is gone; ending");
    // First the cancellation, for prompts not yet begun as well, then the "no"
    // to an open question: the other way round the agent would go on working
    // with the refusal.
    cancel.cancel_own(usize::MAX);
    drop(open);
    let _ = shutdown_tx.send(true);
}

/// See to it that the process ends after the main agent did, even if the
/// orderly end fails.
///
/// This takes a thread of its own. A tool that never yields, such as a `glob`
/// over a whole disk, cannot be aborted, and it can keep the runtime from
/// noticing anything at all, signals included. Nobody would be left to kill
/// this process then. The registry files it leaves behind are removed by
/// whoever lists the agents next.
fn end_after_main(stream: &UnixStream) -> std::io::Result<()> {
    let watched = stream.try_clone()?;
    std::thread::Builder::new().spawn(move || {
        // The end of the connection is reported unasked, except when the other
        // side has only stopped sending.
        #[cfg(target_os = "linux")]
        let events = libc::POLLRDHUP;
        #[cfg(not(target_os = "linux"))]
        let events = 0;
        let mut poll = libc::pollfd {
            fd: watched.as_raw_fd(),
            events,
            revents: 0,
        };
        // Safety: poll(2) on one descriptor that `watched` keeps open.
        while unsafe { libc::poll(&mut poll, 1, -1) } < 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {}
        std::thread::sleep(SHUTDOWN_DRAIN_TIMEOUT + Duration::from_secs(1));
        std::process::exit(1);
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `follow_main` between a pretended main agent and a pretended agent.
    struct Rig {
        main: mpsc::UnboundedSender<ToSub>,
        sent: mpsc::UnboundedReceiver<ToMain>,
        input: mpsc::Receiver<AgentInput>,
        approvals: mpsc::Sender<ApprovalRequest>,
        cancel: Arc<CancelToken>,
        shutdown: watch::Receiver<bool>,
        task: tokio::task::JoinHandle<()>,
    }

    fn rig() -> Rig {
        let (main, rx) = mpsc::unbounded_channel();
        let (tx, sent) = mpsc::unbounded_channel();
        let (input_tx, input) = mpsc::channel(4);
        let (approvals, approval_rx) = mpsc::channel(4);
        let (shutdown_tx, shutdown) = watch::channel(false);
        let cancel = Arc::new(CancelToken::default());
        let task = tokio::spawn(follow_main(
            MainLink { tx, rx },
            input_tx,
            approval_rx,
            cancel.clone(),
            shutdown_tx,
        ));
        Rig {
            main,
            sent,
            input,
            approvals,
            cancel,
            shutdown,
            task,
        }
    }

    impl Rig {
        async fn run(&mut self, job: u64) {
            let text = format!("prompt {job}");
            self.main.send(ToSub::Run { job, text }).unwrap();
            match self.input.recv().await {
                Some(AgentInput::Assigned { job: got, text }) => {
                    assert_eq!((got, text), (job, format!("prompt {job}")));
                }
                other => panic!("{other:?}"),
            }
        }

        /// Put a question and return its number and where the answer comes.
        async fn ask(&mut self) -> (u64, oneshot::Receiver<Verdict>) {
            let (response, answer) = oneshot::channel();
            let request = ApprovalRequest {
                asker: None,
                tool_name: "bash".into(),
                args: json!({"command": "ls"}),
                response,
            };
            self.approvals.send(request).await.unwrap();
            match self.sent.recv().await {
                Some(ToMain::Ask { request, .. }) => (request, answer),
                other => panic!("{other:?}"),
            }
        }

        fn answer(&self, request: u64, approved: bool) {
            let answer = ToSub::Answer { request, approved };
            self.main.send(answer).unwrap();
        }
    }

    #[tokio::test]
    async fn a_cancellation_reaches_its_own_prompt_only() {
        let mut rig = rig();
        rig.run(10).await;
        rig.main.send(ToSub::Cancel { job: 9 }).unwrap();
        rig.main.send(ToSub::Cancel { job: 11 }).unwrap();
        rig.run(11).await;
        assert!(!rig.cancel.own_cancelled(1));
        // Not begun by the agent yet, which does not matter.
        rig.main.send(ToSub::Cancel { job: 11 }).unwrap();
        // Late, for a prompt that is over.
        rig.main.send(ToSub::Cancel { job: 10 }).unwrap();
        rig.run(12).await;
        assert!(rig.cancel.own_cancelled(2));
        assert!(!rig.cancel.own_cancelled(3));
    }

    #[tokio::test]
    async fn an_answer_counts_for_its_own_question_only() {
        let mut rig = rig();
        rig.run(1).await;
        let (first, answer) = rig.ask().await;
        rig.answer(first, true);
        assert_eq!(answer.await, Ok(Verdict::Yes));
        let (second, answer) = rig.ask().await;
        rig.answer(first, true);
        rig.answer(second + 1, true);
        rig.answer(second, false);
        assert_eq!(answer.await, Ok(Verdict::No));
    }

    #[tokio::test]
    async fn the_end_of_the_link_stops_everything_and_approves_nothing() {
        let mut rig = rig();
        rig.run(1).await;
        let (_, answer) = rig.ask().await;
        drop(rig.main);
        assert!(answer.await.is_err(), "no answer, which is a no");
        assert!(rig.cancel.own_cancelled(1), "raised before the refusal");
        assert!(rig.cancel.own_cancelled(2), "nor does a later turn run");
        rig.task.await.unwrap();
        assert!(*rig.shutdown.borrow());
    }

    /// The agent's task has ended, so nobody would answer another prompt.
    #[tokio::test]
    async fn a_prompt_nobody_takes_ends_the_link() {
        let rig = rig();
        drop(rig.input);
        let text = String::new();
        rig.main.send(ToSub::Run { job: 1, text }).unwrap();
        rig.task.await.unwrap();
        assert!(*rig.shutdown.borrow());
    }
}
