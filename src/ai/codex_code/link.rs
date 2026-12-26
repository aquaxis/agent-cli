//! The link to the resident app-server: the child with its queue, and the hold
//! of one turn on it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, OwnedMutexGuard};
use tokio::time::Instant;

use super::rpc::{
    answer_line, read_message, refusal, refused_call, request, turn_id_of, Incoming, MethodName,
    RpcError, RpcMessage, NO_RESULT, TOOL_CALL, TURN_OVER,
};
use super::settings::Settings;
use super::{StderrRx, STDERR_CHANNEL_LINES};
use crate::ai::cli_child::{self, first_reply, StderrTail, StdoutLines, TurnClock};
use crate::ai::hosted::{codex_result, SeenCalls, ToolRequest, REPEATED};
use crate::ai::{HostedResult, ProviderEvent};
use crate::error::Result;

/// Limit for starting the app-server up to its `initialize` answer. It is a
/// local program that asks nobody, and a cancellation cannot end this wait.
pub(super) const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a cancelled turn may take to end in codex before the link is
/// dropped. The next turn waits for it.
const INTERRUPT_GRACE: Duration = Duration::from_secs(5);
/// How long the output of a child that takes no more input is still read. What
/// it said before it went is worth more than the write error.
const BROKEN_PIPE_GRACE: Duration = Duration::from_millis(500);

/// One resident `codex app-server --listen stdio://` child: a link that
/// survives across turns (its thread ids live in rollout files on disk, so a
/// respawned link resumes where it left off — probed cross-process). The turn
/// driver holds the provider's `server` mutex for the whole turn, so the link
/// is strictly single-flight: one request waits for its answer at a time.
pub(super) struct AppServer {
    pub(super) child: Child,
    /// Newline-delimited JSON-RPC 2.0 from the server.
    stdout: StdoutLines,
    /// The server's stdin: one JSON line per request. Written only by
    /// [`AppServer::step`] and [`AppServer::send`].
    stdin: ChildStdin,
    /// What is still to be written. It outlives a dropped turn, so a line is
    /// never left half written.
    outbox: VecDeque<u8>,
    /// Set once the server takes no more input: the error, and until when its
    /// output is still read.
    broken: Option<(String, Instant)>,
    /// `capabilities.experimentalApi` was asked for. It cannot be added later.
    pub(super) experimental: bool,
    /// Lines of the child's stderr kept for error messages (drained by a
    /// dedicated task; an undrained pipe would block the child).
    stderr_tail: StderrRx,
}

impl AppServer {
    /// The stderr text after stdout ended or a write failed. The child is
    /// exiting, so its last words are waited for, but not for ever: a process
    /// it started can hold the pipe open.
    async fn stderr_at_exit(&mut self) -> String {
        let mut tail = StderrTail::default();
        let drain = async {
            while let Some(line) = self.stderr_tail.recv().await {
                tail.push(line);
            }
        };
        let _ = tokio::time::timeout(Duration::from_millis(500), drain).await;
        tail.text()
    }

    /// The stderr text available right now (non-blocking snapshot of the
    /// tail buffer, used in error paths without awaiting the drain).
    pub(super) fn stderr_now(&mut self) -> String {
        let mut tail = StderrTail::default();
        while let Ok(line) = self.stderr_tail.try_recv() {
            tail.push(line);
        }
        tail.text()
    }
}

impl Drop for AppServer {
    /// agent-cli never lets an orphan survive: dropping the provider (or the
    /// link) kills the resident child. `kill_on_drop` is belt and braces.
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// How [`AppServer::step`] ended.
enum Step {
    Read(RpcMessage),
    /// Part of the outbox is written, or the server takes no more.
    Wrote,
    /// stdout reached its end.
    Eof,
    /// The deadline passed.
    Expired,
}

impl AppServer {
    /// Queue one JSON line. What the pipe takes at once is written at once, so
    /// that an answer does not wait for the next turn when this one is over.
    pub(super) fn send(&mut self, line: &str) {
        if self.broken.is_some() {
            return;
        }
        self.outbox.extend(line.as_bytes());
        self.outbox.push_back(b'\n');
        while !self.outbox.is_empty() {
            let Some(written) = self.stdin.write(self.outbox.as_slices().0).now_or_never() else {
                return;
            };
            self.written(written);
        }
    }

    /// Account for one write. After an error nothing is written any more.
    fn written(&mut self, written: std::io::Result<usize>) {
        let error = match written {
            Ok(0) => std::io::Error::from(std::io::ErrorKind::WriteZero),
            Ok(n) => {
                self.outbox.drain(..n);
                return;
            }
            Err(e) => e,
        };
        self.outbox.clear();
        self.broken = Some((error.to_string(), Instant::now() + BROKEN_PIPE_GRACE));
    }

    /// Read one message or write a piece of the outbox, whichever is possible:
    /// a server that waits for its output to be read would never read a line
    /// that has to be written first. Can be dropped at any time without loss.
    async fn step(&mut self, deadline: Instant) -> Step {
        let deadline = match &self.broken {
            Some((_, until)) => deadline.min(*until),
            None => deadline,
        };
        tokio::select! {
            biased;
            written = self.stdin.write(self.outbox.as_slices().0), if !self.outbox.is_empty() => {
                self.written(written);
                Step::Wrote
            }
            msg = read_message(&mut self.stdout) => msg.map_or(Step::Eof, Step::Read),
            _ = tokio::time::sleep_until(deadline) => Step::Expired,
        }
    }

    /// What a step brought: a message, nothing yet, or why there will be none.
    /// Every request of the server except a tool call is refused here.
    async fn outcome(&mut self, step: Step) -> std::result::Result<Option<RpcMessage>, RpcError> {
        let msg = match step {
            Step::Wrote => return Ok(None),
            Step::Eof => return Err(RpcError::Lost(self.stderr_at_exit().await)),
            Step::Expired => {
                let tail = self.stderr_now();
                return Err(match &self.broken {
                    Some((e, _)) => RpcError::Write(format!("{e} {tail}")),
                    None => RpcError::TimedOut(tail),
                });
            }
            Step::Read(RpcMessage::Malformed) => {
                return Err(RpcError::Malformed(self.stderr_now()));
            }
            Step::Read(msg) => msg,
        };
        if let RpcMessage::Request { id, method, params } = &msg {
            if method != TOOL_CALL {
                let line = match refusal(method, params).0 {
                    Ok(result) => answer_line(id, result),
                    Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }).to_string(),
                };
                self.send(&line);
            }
        }
        Ok(Some(msg))
    }

    /// The next message, with the outbox written meanwhile.
    async fn next_message(
        &mut self,
        deadline: Instant,
    ) -> std::result::Result<RpcMessage, RpcError> {
        loop {
            let step = self.step(deadline).await;
            if let Some(msg) = self.outcome(step).await? {
                return Ok(msg);
            }
        }
    }

    /// Send one request and await its answer. What arrives in between is put
    /// into `inbox` in its order: a turn's first notifications can come before
    /// the answer to the `turn/start` that opened it.
    pub(super) async fn call(
        &mut self,
        seq: &AtomicU64,
        inbox: &mut VecDeque<Incoming>,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> std::result::Result<Value, RpcError> {
        let id = seq.fetch_add(1, Ordering::Relaxed);
        self.send(&request(id, method, params));
        loop {
            match self.next_message(deadline).await? {
                // One request waits at a time, so the next answer is its own.
                // Another one means the numbering is off, and is reported
                // instead of being taken for this request's.
                RpcMessage::Answer(got, _) if got != json!(id) => {
                    return Err(RpcError::OutOfOrder(got, id));
                }
                RpcMessage::Answer(_, (Some(result), None)) => return Ok(result),
                RpcMessage::Answer(_, (None, Some(err))) => return Err(RpcError::Refused(err)),
                RpcMessage::Answer(..) => return Err(RpcError::NotAResponse),
                other => inbox.extend(incoming(other)),
            }
        }
    }

    /// Stop a turn and read up to its end, so that nothing of it is left for
    /// the next one. `open` are the calls it waits for; they and those that
    /// still come are answered with an error. False when the end did not come.
    async fn interrupt(
        &mut self,
        seq: &AtomicU64,
        thread: &str,
        turn: &str,
        open: Vec<Value>,
    ) -> bool {
        let deadline = Instant::now() + INTERRUPT_GRACE;
        let id = seq.fetch_add(1, Ordering::Relaxed);
        let params = json!({ "threadId": thread, "turnId": turn });
        // First, so that the model gets no chance to go on with the errors.
        self.send(&request(id, "turn/interrupt", params));
        for call in open {
            self.send(&answer_line(&call, codex_result(TURN_OVER, true)));
        }
        let (mut answered, mut ended) = (false, false);
        while !(answered && ended && self.outbox.is_empty()) {
            let step = self.step(deadline).await;
            match self.outcome(step).await {
                // An error answer too: the turn ended by itself meanwhile, and
                // its end is on the way or already read.
                Ok(Some(RpcMessage::Answer(got, _))) if got == json!(id) => answered = true,
                Ok(Some(RpcMessage::Notice(Some(MethodName::TurnCompleted), params))) => {
                    ended |= turn_id_of(&params) == Some(turn);
                }
                Ok(Some(RpcMessage::Request { id, method, .. })) if method == TOOL_CALL => {
                    self.send(&answer_line(&id, codex_result(TURN_OVER, true)));
                }
                Ok(_) => {}
                Err(_) => return false,
            }
        }
        true
    }
}

/// What a message means to a turn; `None` for one nobody uses.
fn incoming(msg: RpcMessage) -> Option<Incoming> {
    match msg {
        RpcMessage::Notice(class, params) => Some(Incoming::Notice(class?, params)),
        RpcMessage::Request { id, method, params } if method == TOOL_CALL => {
            Some(Incoming::Call(id, params))
        }
        RpcMessage::Request { method, params, .. } => {
            Some(Incoming::Refused(refusal(&method, &params).1))
        }
        RpcMessage::Answer(..) | RpcMessage::Malformed => None,
    }
}

/// Where the link stands, for the moment the turn is dropped.
pub(super) enum LinkState {
    /// Nothing is under way.
    Idle,
    /// A request waits for its answer.
    Waiting,
    /// Codex runs this turn.
    Running { thread: String, turn: String },
}

/// A tool call of codex that agent-cli works on.
pub(super) struct OpenCall {
    /// The id of the request to answer.
    id: Value,
    reply: oneshot::Receiver<HostedResult>,
}

/// The link as one turn holds it, exclusively and to its end. Dropping it in
/// the middle is how a turn is cancelled, so the clean-up is in `Drop`.
pub(super) struct LinkGuard {
    /// `Some` until `drop` hands it on.
    pub(super) slot: Option<OwnedMutexGuard<Option<AppServer>>>,
    pub(super) seq: Arc<AtomicU64>,
    pub(super) inbox: VecDeque<Incoming>,
    pub(super) state: LinkState,
    pub(super) clock: TurnClock,
    /// The calls that wait for their result. Dropping one withdraws it.
    pub(super) calls: Vec<OpenCall>,
    /// Those passed on in this turn. A call of an earlier one names its turn
    /// and is refused for that.
    pub(super) seen: SeenCalls,
}

impl LinkGuard {
    /// Replace the server; `None` ends the child.
    pub(super) fn set_server(&mut self, server: Option<AppServer>) {
        if let Some(slot) = self.slot.as_mut() {
            **slot = server;
        }
    }

    pub(super) fn answer(&mut self, id: &Value, result: Value) {
        if let Some(server) = self.slot.as_mut().and_then(|slot| slot.as_mut()) {
            server.send(&answer_line(id, result));
        }
    }

    /// Pass a call on to the agent loop. From here on its receiver is watched
    /// by [`LinkGuard::next`], and the clock stands still.
    pub(super) fn host(&mut self, id: Value, call: ToolRequest) -> ProviderEvent {
        let (reply, receiver) = oneshot::channel();
        self.calls.push(OpenCall {
            id,
            reply: receiver,
        });
        self.clock.stop();
        ProviderEvent::HostedCall {
            name: call.name,
            args: call.args,
            reply,
        }
    }

    /// Whether the call may be passed on: not one with an id that was passed on
    /// before. While the first one is open, its answer serves both; afterwards
    /// the repeated one is refused.
    pub(super) fn is_first(&mut self, id: &Value) -> bool {
        if self.seen.first_request(id) {
            return true;
        }
        if !self.calls.iter().any(|call| call.id == *id) {
            self.answer(id, codex_result(REPEATED, true));
        }
        false
    }

    /// Take a call off the list.
    fn close(&mut self, at: usize) -> OpenCall {
        let call = self.calls.remove(at);
        if self.calls.is_empty() {
            self.clock.go_on();
        }
        call
    }

    /// Codex has ended the turn. Nobody waits for its calls any more; the
    /// answers only keep the link tidy.
    pub(super) fn turn_ended(&mut self) {
        self.state = LinkState::Idle;
        for call in std::mem::take(&mut self.calls) {
            self.answer(&call.id, codex_result(TURN_OVER, true));
        }
        self.take_refusals();
    }

    /// [`AppServer::call`], with the link dropped unless its state is known
    /// afterwards. A late answer would otherwise be read by the next request,
    /// and every later one be off by one.
    pub(super) async fn call(
        &mut self,
        method: &str,
        params: Value,
    ) -> std::result::Result<Value, RpcError> {
        let deadline = self.clock.deadline();
        let Some(server) = self.slot.as_mut().and_then(|slot| slot.as_mut()) else {
            return Err(RpcError::Lost(String::new()));
        };
        self.state = LinkState::Waiting;
        let answer = server
            .call(&self.seq, &mut self.inbox, method, params, deadline)
            .await;
        self.state = LinkState::Idle;
        if matches!(&answer, Err(e) if !matches!(e, RpcError::Refused(_))) {
            self.set_server(None);
        }
        answer
    }

    /// The next thing for the running turn: first what came in while an answer
    /// was awaited. Results of hosted calls are passed on to codex meanwhile.
    /// An error drops the link and withdraws every call.
    pub(super) async fn next(&mut self) -> std::result::Result<Incoming, RpcError> {
        loop {
            match self.inbox.pop_front() {
                Some(Incoming::Notice(MethodName::RequestResolved, params)) => {
                    // Codex does not want this answer any more.
                    let id = params.get("requestId");
                    if let Some(at) = self.calls.iter().position(|c| Some(&c.id) == id) {
                        self.close(at);
                    }
                    continue;
                }
                Some(item) => return Ok(item),
                None => {}
            }
            let deadline = self.clock.deadline();
            let Some(server) = self.slot.as_mut().and_then(|slot| slot.as_mut()) else {
                return Err(RpcError::Lost(String::new()));
            };
            let step = tokio::select! {
                biased;
                (at, result) = first_reply(&mut self.calls, |call| &mut call.reply) => {
                    let call = self.close(at);
                    let result = match result {
                        Some(r) => codex_result(&r.content, r.is_error),
                        None => codex_result(NO_RESULT, true),
                    };
                    self.answer(&call.id, result);
                    continue;
                }
                step = server.step(deadline) => step,
            };
            match server.outcome(step).await {
                Ok(msg) => self.inbox.extend(msg.and_then(incoming)),
                Err(e) => {
                    self.state = LinkState::Idle;
                    self.calls.clear();
                    self.set_server(None);
                    return Err(e);
                }
            }
        }
    }

    /// Empty the inbox, keeping the lines about refused requests: the
    /// notifications belong to no turn of ours, and neither do the calls,
    /// which are refused.
    pub(super) fn take_refusals(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        while let Some(item) = self.inbox.pop_front() {
            match item {
                Incoming::Refused(line) => lines.push(line),
                Incoming::Call(id, params) => {
                    self.answer(&id, refused_call());
                    lines.push(refusal(TOOL_CALL, &params).1);
                }
                Incoming::Notice(..) => {}
            }
        }
        lines
    }
}

impl Drop for LinkGuard {
    fn drop(&mut self) {
        let (thread, turn) = match std::mem::replace(&mut self.state, LinkState::Idle) {
            LinkState::Idle => return,
            // Cancelled before the answer: whether a turn runs is unknown, and
            // without its id it could not be stopped.
            LinkState::Waiting => return self.set_server(None),
            LinkState::Running { thread, turn } => (thread, turn),
        };
        // Its end was received and only not looked at yet.
        let ended = self.inbox.iter().any(|item| {
            matches!(item, Incoming::Notice(MethodName::TurnCompleted, params)
                if turn_id_of(params) == Some(turn.as_str()))
        });
        if ended {
            return self.turn_ended();
        }
        // Codex goes on working, and would add the next `turn/start` to this
        // turn. The lock moves into the task, so the next turn waits for the
        // end of this one.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return self.set_server(None);
        };
        let Some(mut slot) = self.slot.take() else {
            return;
        };
        let seq = self.seq.clone();
        // Those that came in and were not looked at yet, too.
        let open: Vec<Value> = self
            .calls
            .drain(..)
            .map(|call| call.id)
            .chain(self.inbox.drain(..).filter_map(|item| match item {
                Incoming::Call(id, _) => Some(id),
                _ => None,
            }))
            .collect();
        runtime.spawn(async move {
            let stopped = match slot.as_mut() {
                Some(server) => server.interrupt(&seq, &thread, &turn, open).await,
                None => true,
            };
            if !stopped {
                tracing::warn!(target: "agent_cli::ai::codex_code", "the cancelled turn did not end in codex; its app-server is ended");
                *slot = None;
            }
        });
    }
}

/// Spawns the resident `codex app-server --listen stdio://` child. Of the
/// settings only `extra_args` is on its argv; the others are request
/// parameters.
pub(super) async fn spawn_app_server(settings: &Settings, experimental: bool) -> Result<AppServer> {
    let bin = settings.bin.as_path();
    let mut cmd = Command::new(bin);
    cmd.arg("app-server")
        .arg("--listen")
        .arg("stdio://")
        .args(&settings.extra_args);
    let what = format!("{} app-server", bin.display());
    let mut child = cli_child::spawn_piped(cmd, "codex-cli", what)?;
    let stdin = cli_child::take_stdin(&mut child, "codex-cli")?;
    let stdout = cli_child::take_stdout(&mut child, "codex-cli")?;
    let (stderr_tx, stderr_tail) = mpsc::channel(STDERR_CHANNEL_LINES);
    // Read to the end in any case: a process the server started can hold the
    // pipe longer than the link lives.
    cli_child::drain_stderr(&mut child, move |line| {
        let _ = stderr_tx.try_send(line);
        true
    });
    Ok(AppServer {
        child,
        stdout,
        stdin,
        outbox: VecDeque::new(),
        broken: None,
        experimental,
        stderr_tail,
    })
}
