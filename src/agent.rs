use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use futures::future::BoxFuture;
use futures::stream::StreamExt;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, Notify};

use crate::ai::{HostedResult, Message, Provider, ProviderEvent, ToolCall};
use crate::config::{Config, ConfigSource};
use crate::error::Result;
use crate::hand_over::{self, HandOverNews, HandOverRequest, HandOverSlot};
use crate::id::AgentId;
use crate::ipc::client::Delivery;
use crate::ipc::link::ToMain;
use crate::ipc::{IpcMessage, TurnOutcome};
use crate::log::{ConversationLog, LogEvent};
use crate::persona::Persona;
use crate::tools::{ToolCtx, ToolOutput, ToolRegistry};

/// Tool execution approval request sent to the REPL input loop.
///
/// The `agent` task waits for the user's y/N response via `response` oneshot::Sender.
pub struct ApprovalRequest {
    /// The sub-agent that asks, or `None` for this process's own agent.
    pub asker: Option<String>,
    pub tool_name: String,
    pub args: Value,
    pub response: oneshot::Sender<Verdict>,
}

/// The answer to an [`ApprovalRequest`]. Only `Yes` lets the tool run, and so
/// does no answer at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Yes,
    No,
    /// No, and stop the prompt the call belongs to.
    Cancel,
}

/// Cooperative cancellation shared by the REPL input loop and the agent task.
///
/// Two kinds of request end up here. `flag` cancels the turn that is running,
/// whoever started it. `own_up_to` cancels the user's own turns by number, up
/// to and including the one it holds: the user can ask to stop a prompt before
/// the agent has started on it, and a flag alone would be cleared when that
/// turn begins. Own turns are counted from 1 in the order they were submitted;
/// the input loop, the agent and the display each count the same sequence.
///
/// `notify` wakes up an in-flight await so a cancel is noticed without waiting
/// for the next provider chunk or for a tool to return. Shared as
/// `Arc<CancelToken>`, in the same way as `Agent::auto_approve`.
#[derive(Debug, Default)]
pub struct CancelToken {
    flag: AtomicBool,
    /// The number of the running turn if it is the user's own, else 0.
    running_own: AtomicUsize,
    own_up_to: AtomicUsize,
    notify: Notify,
}

impl CancelToken {
    /// Cancel the running turn (idempotent) and wake every `cancelled()`
    /// waiter.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Cancel the user's own turns up to number `turn`, started or not.
    pub fn cancel_own(&self, turn: usize) {
        self.own_up_to.fetch_max(turn, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Whether the user's own turn number `turn` has been cancelled.
    pub fn own_cancelled(&self, turn: usize) -> bool {
        turn > 0 && turn <= self.own_up_to.load(Ordering::SeqCst)
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
            || self.own_cancelled(self.running_own.load(Ordering::SeqCst))
    }

    /// Called at the start of every turn: `own` is its number, 0 for a turn
    /// another agent asked for. Clears the flag, so a cancellation raised while
    /// the agent was idle never leaks into a later turn.
    pub fn begin_turn(&self, own: usize) {
        self.flag.store(false, Ordering::SeqCst);
        self.running_own.store(own, Ordering::SeqCst);
    }

    /// The cancelled turn has unwound.
    pub fn reset(&self) {
        self.begin_turn(0);
    }

    /// Resolve as soon as the token is cancelled. The `notified()` future is
    /// registered *before* the flag is re-checked, so a cancellation raised
    /// between the two cannot be missed.
    pub async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// Content recorded for a tool call that never produced a result because the
/// turn was cancelled.
const CANCELLED_TOOL_OUTPUT: &str = "cancelled by user";

/// The same for a call in an answer that ended with a provider error.
const BROKEN_OFF_TOOL_OUTPUT: &str = "not run: the answer broke off with an error";

/// A hosted call the backend gave up, by dropping the receiver of its answer or
/// by ending the turn, while its question was open or its tool was running.
const WITHDRAWN_TOOL_OUTPUT: &str = "abandoned: the backend gave the call up before it finished";

/// The same before the call was started.
const NOT_STARTED_TOOL_OUTPUT: &str = "not run: the backend gave the call up before it started";

/// How long a `--exit-when-idle` agent keeps draining its queue after it has
/// raised `stopping` for its quiet exit. It covers an input the IPC server
/// accepted (and acked) just before the flag went up but that is still being
/// handed over (conn task -> IPC channel -> forwarder -> the input queue: two
/// in-process channel hops). Anything arriving in the window is served and the
/// window starts again; the exit happens only after a window with no input.
const QUIET_EXIT_SETTLE: std::time::Duration = std::time::Duration::from_millis(250);

/// One `Message::ToolResult` per tool call left unresolved by a cancellation.
///
/// An assistant message carrying `tool_calls` must be followed by a matching
/// result for every call, otherwise the next request is rejected by
/// OpenAI-shaped providers — so a cancelled turn fills the gaps itself.
pub fn cancel_tool_results(unresolved: &[(String, String, Value)]) -> Vec<Message> {
    failed_tool_results(unresolved, CANCELLED_TOOL_OUTPUT)
}

fn failed_tool_results(calls: &[(String, String, Value)], why: &str) -> Vec<Message> {
    calls
        .iter()
        .map(|(id, _name, _args)| Message::ToolResult {
            tool_use_id: id.clone(),
            content: why.to_string(),
            is_error: true,
        })
        .collect()
}

/// What every tool call of a turn needs besides its name and arguments.
struct CallScope<'a> {
    event_tx: &'a mpsc::Sender<AgentEvent>,
    log: Option<&'a ConversationLog>,
    ctx: ToolCtx,
}

/// How [`Agent::run_call`] ended.
enum CallEnd {
    /// The call has its result, a refusal included, and it has been reported.
    Finished(ToolOutput),
    /// The turn was cancelled while the tool ran. Nothing has been reported.
    Cancelled,
    /// The turn may move while its question was open. Nothing has been
    /// reported, and the question is closed.
    Moving,
    /// Nobody wants the result any more. Nothing has been reported.
    Withdrawn,
}

/// A [`ProviderEvent::HostedCall`] on its way through the turn.
struct HostedCall {
    id: String,
    name: String,
    args: Value,
    reply: oneshot::Sender<HostedResult>,
    /// What the model wrote and thought between the call before and this one.
    text: String,
    reasoning: String,
}

impl HostedCall {
    /// Record the text so far together with the call. A result has to follow.
    async fn record(&mut self, history: &mut Vec<Message>, log: Option<&ConversationLog>) {
        if let Some(l) = log.filter(|_| !self.text.is_empty()) {
            l.write(LogEvent::Assistant { text: &self.text }).await.ok();
        }
        let reasoning = std::mem::take(&mut self.reasoning);
        history.push(Message::Assistant {
            content: std::mem::take(&mut self.text),
            tool_calls: vec![ToolCall {
                id: self.id.clone(),
                name: self.name.clone(),
                arguments: self.args.clone(),
            }],
            reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
        });
    }

    fn result(&self, output: &ToolOutput) -> Message {
        Message::ToolResult {
            tool_use_id: self.id.clone(),
            content: output.content.clone(),
            is_error: !output.ok,
        }
    }
}

/// The hosted call that is being worked on, if any.
///
/// Its future may stop anywhere, also while it holds the log's lock or stands
/// first in the line for the event channel. Whoever then awaits the same thing
/// without polling it waits for ever, so everything the turn awaits while a
/// call may be open goes through [`alongside`](Self::alongside).
#[derive(Default)]
struct OpenHosted<'a> {
    running: Option<BoxFuture<'a, (HostedCall, ToolOutput)>>,
    /// The end of the call, until it is collected.
    ended: Option<(HostedCall, ToolOutput)>,
}

impl<'a> OpenHosted<'a> {
    fn start(&mut self, call: impl Future<Output = (HostedCall, ToolOutput)> + Send + 'a) {
        self.running = Some(Box::pin(call));
    }

    fn is_open(&self) -> bool {
        self.running.is_some() || self.ended.is_some()
    }

    fn poll_call(&mut self, cx: &mut Context<'_>) {
        if let Some(Poll::Ready(end)) = self.running.as_mut().map(|call| call.as_mut().poll(cx)) {
            self.running = None;
            self.ended = Some(end);
        }
    }

    /// Await `work` while the call goes on.
    async fn alongside<T>(&mut self, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        std::future::poll_fn(|cx| {
            self.poll_call(cx);
            work.as_mut().poll(cx)
        })
        .await
    }

    /// The end of the call; never, if there is none. Dropping this future loses
    /// nothing.
    async fn finished(&mut self) -> (HostedCall, ToolOutput) {
        std::future::poll_fn(|cx| {
            self.poll_call(cx);
            self.ended.take().map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }
}

#[derive(Debug, Clone)]
pub enum AgentInput {
    UserPrompt(String),
    /// A prompt from the main agent this one works for. It is the user's own as
    /// far as the turn goes; its end is reported as `Done` over the link.
    Assigned {
        job: u64,
        text: String,
    },
    PeerPrompt {
        from: AgentId,
        from_name: Option<String>,
        text: String,
        reply_to: Option<PathBuf>,
    },
    SetSystemPrompt(String),
    /// Initialize conversation history (keep only system prompt, remove all User/Assistant/ToolResult).
    /// Issued from the REPL command `/clear`.
    ClearHistory,
    Cancel,
    /// Text to add to the conversation **without running a turn**: the result
    /// of a `!` command the user ran in their own terminal. The agent appends
    /// it and goes back to waiting — no provider request, no events — so the
    /// next question carries it.
    Context {
        text: String,
        /// What produced the text, for the conversation log only.
        source: ContextSource,
    },
}

/// Where an [`AgentInput::Context`] message came from.
#[derive(Debug, Clone)]
pub enum ContextSource {
    /// A `!<command>` run at the REPL prompt.
    Shell { command: String, status: String },
    /// A result another agent reported with the context delivery of `send_to`.
    /// Unlike a peer *prompt*, it costs this agent no turn.
    Peer {
        from: AgentId,
        from_name: Option<String>,
    },
}

/// The text a reported result is appended as: the same header shape a peer
/// prompt already carries, so a model reading its own history sees the two
/// alike and can tell which child reported what.
pub fn peer_context_text(from: &AgentId, from_name: Option<&str>, text: &str) -> String {
    let header = match from_name {
        Some(n) => format!("[peer report from {} ({})]", n, from.as_str()),
        None => format!("[peer report from {}]", from.as_str()),
    };
    format!("{header}\n{text}")
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// Start of a turn, emitted exactly once before any other event of that
    /// turn. It prints nothing; it is the boundary the REPL's progress
    /// indicator starts its spinner and elapsed-time count from.
    TurnStart,
    /// The next turn answers another agent's prompt, not a line typed here.
    /// Emitted right before that turn's `TurnStart`; it prints nothing. The
    /// REPL waits for the end of the turn it submitted, so it has to tell the
    /// two apart.
    PeerTurn,
    Thinking {
        text: String,
    },
    Text {
        delta: String,
    },
    ToolCall {
        name: String,
        args: Value,
    },
    ToolResult {
        name: String,
        ok: bool,
        output: String,
    },
    /// End of a turn: the last event of every turn, emitted exactly once,
    /// after a failure and after a cancellation too.
    Done,
    /// Something went wrong during the turn. Never the end of it: the turn's
    /// `Done` follows, and a stream may report more than one error before it.
    Error {
        message: String,
    },
    Info {
        message: String,
    },
}

pub struct Agent {
    pub id: AgentId,
    /// Group this agent belongs to, forwarded to the `spawn` tool so a spawned
    /// peer inherits the same group.
    pub group: Option<crate::id::GroupId>,
    pub persona: Persona,
    pub provider: Box<dyn Provider>,
    pub tools: ToolRegistry,
    pub config: Config,
    /// Path to this agent's config file, forwarded to the `spawn` tool so a
    /// spawned peer inherits the same config (hence the same registry_dir).
    pub config_source: ConfigSource,
    pub registry_dir: std::path::PathBuf,
    /// The agents that created this one, root first. Forwarded to the `spawn`
    /// tool so a peer it creates records the whole chain, and so the depth
    /// limit can be applied.
    pub ancestors: Vec<crate::id::AgentId>,
    pub log: Option<ConversationLog>,
    /// Shared via `Arc<AtomicBool>` for runtime toggle via `/auto` REPL command.
    pub auto_approve: Arc<AtomicBool>,
    /// `[permissions]`, compiled once. A `deny` here outranks `auto_approve`:
    /// a deny list that `/auto on` can switch off is not a deny list.
    pub permissions: Arc<crate::permissions::Ruleset>,
    /// Raised by the REPL when the user presses `Esc` / `Ctrl-C` during a turn
    /// (or types `/cancel`); observed at every await point of `process_turn`.
    /// Governs the CURRENT turn only: a user cancel stops the turn, not the
    /// session — the flag is cleared when the unwind lands so queued prompts
    /// advance without human input.
    pub cancel: Arc<CancelToken>,
    /// Where `/background` leaves its request to move the running turn to a
    /// sub-agent; watched wherever the turn waits, except on a running tool.
    pub hand_over: Arc<HandOverSlot>,
    /// Shared with the IPC server's accept loop (the same flag the front-door
    /// gate answers `agent is stopping; message not accepted` with). THE skip
    /// condition of a dequeued peer prompt: only a genuinely stopping session
    /// refuses its queue. Raised per-turn cancellations never set it, so a
    /// cancelled turn cannot strand the queue behind a state only a manually
    /// typed prompt would clear.
    pub stopping: Arc<AtomicBool>,
    /// `--exit-when-idle` (headless). After an input is processed, an agent
    /// with this set checks its input channel; when no input is queued, the
    /// work is done — it raises `stopping` (the IPC server then refuses new
    /// prompts instead of acking them), serves whatever was accepted before
    /// that, and ends its loop instead of waiting forever for the next prompt.
    /// The owner's join (or the peer's own process exit) follows. Nothing here
    /// raises a cancellation or skips a queued prompt.
    pub exit_when_idle: bool,
    /// Channel to send approval requests to the input loop. `None` means approval is not possible, so deny.
    pub approval_tx: Option<mpsc::Sender<ApprovalRequest>>,
    /// Set in a sub-agent: the link to its main agent, which is then asked
    /// about every tool call that no deny rule refuses.
    pub to_main: Option<mpsc::UnboundedSender<ToMain>>,
    pub history: Vec<Message>,
    /// How the latest turn ended. Every way out of `process_turn` leaves it
    /// set, for whoever has to be told.
    pub outcome: TurnOutcome,
}

impl Agent {
    pub fn build_initial_history(persona: &Persona) -> Vec<Message> {
        vec![Message::System {
            content: persona.to_system_prompt(),
        }]
    }

    pub async fn run(
        mut self,
        mut input_rx: mpsc::Receiver<AgentInput>,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<()> {
        let log = self.log.take();
        // `--exit-when-idle`: set once the flagged agent has found its queue
        // empty after an input and shut the IPC front door (`stopping`). From
        // then on the loop only drains what was accepted before the door
        // closed, then ends (see the quiet-check below the match).
        let mut closing = false;
        // Number of the user's own turns so far; see `CancelToken`.
        let mut own_turns = 0usize;
        loop {
            let msg = if closing {
                match tokio::time::timeout(QUIET_EXIT_SETTLE, input_rx.recv()).await {
                    Ok(Some(msg)) => msg,
                    // Nothing was in flight (or the channel closed): the work
                    // is done.
                    Ok(None) | Err(_) => {
                        if let Some(l) = &log {
                            l.write(LogEvent::System {
                                message: "input quiet: the agent's work is complete; ending the session (exit-when-idle)",
                            })
                            .await
                            .ok();
                        }
                        break;
                    }
                }
            } else {
                match input_rx.recv().await {
                    Some(msg) => msg,
                    None => break,
                }
            };
            match msg {
                AgentInput::UserPrompt(text) => {
                    if let Some(l) = &log {
                        l.write(LogEvent::User { text: &text }).await.ok();
                    }
                    self.history.push(Message::User { content: text });
                    own_turns += 1;
                    self.process_turn(&event_tx, log.as_ref(), own_turns)
                        .await?;
                }
                AgentInput::Assigned { job, text } => {
                    if let Some(l) = &log {
                        l.write(LogEvent::User { text: &text }).await.ok();
                    }
                    self.history.push(Message::User {
                        content: text.clone(),
                    });
                    own_turns += 1;
                    self.process_turn(&event_tx, log.as_ref(), own_turns)
                        .await?;
                    // A turn cut short because this process is stopping was not
                    // cancelled by the user. The end of the link reports it.
                    let stopped = self.outcome == TurnOutcome::Cancelled
                        && self.stopping.load(Ordering::SeqCst);
                    if let Some(main) = self.to_main.as_ref().filter(|_| !stopped) {
                        let _ = main.send(ToMain::Done {
                            job,
                            outcome: self.outcome.clone(),
                            text: self.turn_text(&text),
                        });
                    }
                }
                AgentInput::PeerPrompt {
                    from,
                    from_name,
                    text,
                    reply_to,
                } => {
                    if let Some(l) = &log {
                        l.write(LogEvent::PeerPrompt {
                            from: from.as_str(),
                            text: &text,
                        })
                        .await
                        .ok();
                    }
                    let header = match &from_name {
                        Some(n) => format!("[peer prompt from {} ({})]", n, from.as_str()),
                        None => format!("[peer prompt from {}]", from.as_str()),
                    };
                    // Stopping: skip the turn entirely and answer the asker
                    // truthfully. Without this the queued prompt would
                    // either run a doomed turn after the cancel or be
                    // destroyed unread (the previous shutdown dropped the
                    // queue silently). The gate is the session's stopping
                    // flag — not the per-turn cancel token: a user cancel
                    // on a past turn must not strand the queue (a manual
                    // prompt was the only thing that un-stuck it).
                    // A prompt drained while `closing` was accepted (and
                    // acked) before this agent's own quiet exit shut the
                    // door: it is served, not skipped.
                    if self.stopping.load(Ordering::SeqCst) && !closing {
                        if let Some(l) = &log {
                            l.write(LogEvent::Error {
                                message: "prompt received while stopping; not processed",
                            })
                            .await
                            .ok();
                        }
                        if let Some(reply_socket) = reply_to {
                            let reply = crate::ipc::IpcMessage::PromptReply {
                                from: self.id.clone(),
                                text: "message not processed: the agent was cancelled".to_string(),
                                outcome: Some(TurnOutcome::Cancelled),
                            };
                            if let Err(e) = crate::ipc::client::send(&reply_socket, &reply).await {
                                tracing::warn!(
                                    error = %e,
                                    "failed to send stop reply to {}",
                                    reply_socket.display()
                                );
                            }
                        }
                        event_tx
                            .send(AgentEvent::Info {
                                message: format!(
                                    "prompt from {} skipped: agent is stopping",
                                    from.as_str()
                                ),
                            })
                            .await
                            .ok();
                        continue;
                    }
                    let combined = format!("{header}\n{text}");
                    self.history.push(Message::User {
                        content: combined.clone(),
                    });
                    let _ = event_tx
                        .send(AgentEvent::Info {
                            message: format!("peer prompt received from {}", from.as_str()),
                        })
                        .await;
                    let _ = event_tx.send(AgentEvent::PeerTurn).await;
                    self.process_turn(&event_tx, log.as_ref(), 0).await?;

                    if let Some(reply_socket) = reply_to {
                        let reply = crate::ipc::IpcMessage::PromptReply {
                            from: self.id.clone(),
                            text: self.outcome.reply_text(&self.turn_text(&combined)),
                            outcome: Some(self.outcome.clone()),
                        };
                        if let Err(e) = crate::ipc::client::send(&reply_socket, &reply).await {
                            tracing::warn!(
                                error = %e,
                                "failed to send PromptReply to {}",
                                reply_socket.display()
                            );
                        }
                    }
                }
                AgentInput::SetSystemPrompt(prompt) => {
                    if matches!(self.history.first(), Some(Message::System { .. })) {
                        self.history[0] = Message::System { content: prompt };
                    } else {
                        self.history.insert(0, Message::System { content: prompt });
                    }
                    let _ = event_tx
                        .send(AgentEvent::Info {
                            message: "system prompt updated".into(),
                        })
                        .await;
                }
                AgentInput::ClearHistory => {
                    // Rebuild initial history (System only) from the current persona.
                    // To replace the persona, use SetSystemPrompt separately.
                    let removed = self
                        .history
                        .iter()
                        .filter(|m| !matches!(m, Message::System { .. }))
                        .count();
                    self.history = Agent::build_initial_history(&self.persona);
                    // A backend with a session of its own would otherwise go
                    // on with the conversation that was just cleared.
                    self.provider.reset_conversation().await;
                    let _ = event_tx
                        .send(AgentEvent::Info {
                            message: format!(
                                "conversation history cleared ({removed} message(s) removed; persona retained)"
                            ),
                        })
                        .await;
                }
                AgentInput::Context { text, source } => {
                    // Context only: the conversation grows by one message and
                    // no turn is run — no request to the provider, no answer.
                    // A `!` command stays silent; a peer's report announces
                    // itself in one line, since a result that produced nothing
                    // on screen is indistinguishable from a lost one.
                    match &source {
                        ContextSource::Shell { command, status } => {
                            if let Some(log) = log.as_ref() {
                                let _ = log
                                    .write(crate::log::LogEvent::Shell {
                                        command,
                                        status,
                                        output: &text,
                                    })
                                    .await;
                            }
                        }
                        ContextSource::Peer { from, from_name } => {
                            if let Some(log) = log.as_ref() {
                                let _ = log
                                    .write(crate::log::LogEvent::PeerContext {
                                        from: from.as_str(),
                                        text: &text,
                                    })
                                    .await;
                            }
                            let who = match from_name {
                                Some(n) => format!("{} ({})", n, from.as_str()),
                                None => from.as_str().to_string(),
                            };
                            let _ = event_tx
                                .send(AgentEvent::Info {
                                    message: format!(
                                        "peer report from {who}: {} characters added to the conversation",
                                        text.chars().count()
                                    ),
                                })
                                .await;
                        }
                    }
                    self.history.push(Message::User { content: text });
                }
                AgentInput::Cancel => {
                    let _ = event_tx
                        .send(AgentEvent::Info {
                            message: "cancel requested".into(),
                        })
                        .await;
                }
            }
            // `--exit-when-idle`. After the input is processed, an agent so
            // flagged begins its quiet exit when its input queue is empty: the
            // work is done. The sender side need not be gone — in serve mode
            // the IPC forwarder holds a sender for the life of the session.
            //
            // A prompt the IPC server has accepted (and acked) may still be on
            // its way to this queue (server conn task -> IPC channel ->
            // forwarder -> here). So the exit is two-step: first raise the
            // session's `stopping` flag, so the server answers every new
            // prompt with "agent is stopping; message not accepted" instead
            // of acking it; then drain for `QUIET_EXIT_SETTLE` and serve
            // whatever was already accepted, ending only after a settle with
            // nothing arriving (the loop head above). The owner's join / the
            // serve loop's quiet-exit arm follows the agent task's end.
            if self.exit_when_idle && !closing && Self::input_quiet(&input_rx) {
                self.stopping.store(true, Ordering::SeqCst);
                closing = true;
            }
        }
        Ok(())
    }

    /// The quiet-check of `--exit-when-idle`. Returns `true` when the input
    /// channel holds **no** queued input — the work is done and no other
    /// prompt is waiting, so the quiet exit may begin. A queued input at this
    /// instant keeps the loop alive (the input stays queued; the next `recv`
    /// delivers it). Whether the sender side is still alive does not matter:
    /// a serve-mode agent's channel never closes while the session runs.
    fn input_quiet(rx: &mpsc::Receiver<AgentInput>) -> bool {
        rx.is_empty()
    }

    /// What the model wrote in the turn that `prompt` started.
    fn turn_text(&self, prompt: &str) -> String {
        // The turn's own messages follow its prompt. History compaction at the
        // turn's start removes older messages, so the prompt's index before the
        // turn is no index into the history after it: find the prompt itself
        // (compaction keeps the recent turns verbatim).
        let turn_from = self
            .history
            .iter()
            .rposition(|m| matches!(m, Message::User { content } if content == prompt))
            .map_or(self.history.len(), |at| at + 1);
        self.history[turn_from..]
            .iter()
            .filter_map(|m| match m {
                Message::Assistant { content, .. } if !content.is_empty() => Some(content.as_str()),
                _ => None,
            })
            .fold(String::new(), |mut text, content| {
                // What follows a hosted call may bring its own blank line.
                if !text.is_empty() && !content.starts_with('\n') {
                    text.push('\n');
                }
                text.push_str(content);
                text
            })
    }

    /// Run one turn. `own` is its number when the user submitted it here, 0
    /// when another agent did. How it ended is left in `outcome`.
    async fn process_turn(
        &mut self,
        event_tx: &mpsc::Sender<AgentEvent>,
        log: Option<&ConversationLog>,
        own: usize,
    ) -> Result<()> {
        // A cancellation raised while the agent was idle (e.g. `/cancel` at the
        // prompt) must not cancel this fresh turn; one aimed at this very turn
        // before it began does.
        self.cancel.begin_turn(own);
        self.outcome = TurnOutcome::Answered;

        // Mark the turn boundary for the REPL's progress indicator. Emitted
        // before anything else of this turn (including compaction), so the
        // elapsed time it shows covers the whole turn.
        let _ = event_tx.send(AgentEvent::TurnStart).await;
        // Cancelled before it began: nothing is asked of the provider.
        if self.cancel.is_cancelled() {
            return self.finish_cancelled(event_tx, log, &[]).await;
        }
        // The peer's situation face: the registry entry's turn field is the
        // parent's read at its beat — coarse boundaries only (never per delta,
        // the stream's rate would make the writes churn). Turn start: announce
        // "working" in the registry, so the parent's peer row grows the
        // processing content. The transport is the registry seam, not an IPC
        // message: the parent already re-reads the registry every beat for
        // `live_children_states`, and the entry is what survives a peer that
        // dies mid-turn.
        crate::ipc::registry::set_turn_state(&self.registry_dir, &self.id, Some("working")).await;

        // Hybrid history-window management (opt-in `[history]`). Runs before
        // the provider call so the compacted history is what gets sent.
        if self.config.history.enabled {
            self.maybe_compact_history(event_tx, own).await;
        }

        // Configurable cap (config.toml: [runtime] max_tool_iterations).
        // Default raised from the historical 8 to 24 so design-then-debug
        // orchestrators (the AI conductor generates HDL, then iterates on
        // lint feedback) finish their final fs_write inside the loop.
        let max_iterations = self.config.runtime.max_tool_iterations.max(1);
        // Only a backend whose requests stand alone may have one dropped before
        // it answered.
        let interruptible = self.provider.turn_can_move();
        let scope = CallScope {
            event_tx,
            log,
            ctx: ToolCtx {
                self_id: self.id.clone(),
                group: self.group.clone(),
                registry_dir: self.registry_dir.clone(),
                config_source: self.config_source.clone(),
                event_tx: Some(event_tx.clone()),
                ancestors: self.ancestors.clone(),
                spawn_limits: crate::swarm::SpawnLimits::from(&self.config.spawn),
                spawn_exit_when_idle: self.config.spawn.exit_when_idle,
            },
        };
        let mut iteration = 0;
        while iteration < max_iterations {
            if self.cancel.is_cancelled() {
                return self.finish_cancelled(event_tx, log, &[]).await;
            }
            if self.try_hand_over(event_tx, log, own, &[]).await? {
                return Ok(());
            }
            let specs = self.tools.specs();
            let mut stream = match tokio::select! {
                biased;
                _ = self.cancel.cancelled(), if interruptible => None,
                _ = self.hand_over.offered(own), if interruptible => None,
                opened = self.provider.complete_stream(&self.history, &specs) => Some(opened),
            } {
                // The head of the loop finds out which of the two it was.
                None => continue,
                Some(Ok(s)) => s,
                Some(Err(e)) => {
                    let message = e.to_string();
                    self.outcome = TurnOutcome::Failed {
                        message: message.clone(),
                    };
                    if let Some(l) = log {
                        l.write(LogEvent::Error { message: &message }).await.ok();
                    }
                    let _ = event_tx
                        .send(AgentEvent::Error {
                            message: message.clone(),
                        })
                        .await;
                    // Always emit a `Done` even on error, so the REPL input loop
                    // does not get stuck in Pending state.
                    crate::ipc::registry::clear_turn_state(&self.registry_dir, &self.id).await;
                    let _ = event_tx.send(AgentEvent::Done).await;
                    return Ok(());
                }
            };

            let mut assistant_text = String::new();
            let mut reasoning = String::new();
            let mut pending_tools: Vec<(String, String, Value)> = Vec::new();
            // The first one is the cause; what follows it is a consequence.
            let mut error: Option<String> = None;
            let mut cancelled = false;
            let mut moving = false;

            // Calls of a backend that runs its own agent loop. They run while
            // the stream goes on, one at a time, because a sub-agent's link
            // holds one open question. `open` borrows the agent, so what they
            // add to the history is kept in `hosted` until the stream has ended.
            let mut hosts = false;
            let mut hosted: Vec<Message> = Vec::new();
            let mut waiting: VecDeque<HostedCall> = VecDeque::new();
            let stream_over = CancelToken::default();
            let mut open = OpenHosted::default();

            loop {
                while !open.is_open() && !self.cancel.is_cancelled() {
                    let Some(mut call) = waiting.pop_front() else {
                        break;
                    };
                    call.record(&mut hosted, log).await;
                    if call.reply.is_closed() {
                        hosted.push(call.result(&ToolOutput::err(NOT_STARTED_TOOL_OUTPUT)));
                        continue;
                    }
                    open.start(self.run_hosted(&scope, call, &stream_over));
                }
                // `biased` so a raised cancellation wins over an already-ready
                // chunk; on cancel the stream is dropped, ending the response
                // body read.
                let ev = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => {
                        cancelled = true;
                        break;
                    }
                    // The answer is thrown away when the turn moves, and a
                    // hosted call in it must not be.
                    _ = self.hand_over.offered(own), if !hosts => {
                        moving = true;
                        break;
                    }
                    // Before the stream, so that a call that has finished is
                    // not taken for one the end of the stream cut off.
                    (call, output) = open.finished(), if open.is_open() => {
                        hosted.push(call.result(&output));
                        // The backend may have lost interest meanwhile.
                        let _ = call.reply.send(HostedResult {
                            content: output.content,
                            is_error: !output.ok,
                        });
                        continue;
                    }
                    ev = stream.next() => match ev {
                        Some(ev) => ev,
                        None => break,
                    },
                };
                // An open call goes on meanwhile; see `OpenHosted`.
                let handle = async {
                    match ev {
                        ProviderEvent::Thinking { text } => {
                            if let Some(l) = log {
                                l.write(LogEvent::Thinking { text: &text }).await.ok();
                            }
                            // Accumulate before the send moves `text`. Stored on
                            // the assistant message and echoed back next request
                            // (DeepSeek thinking mode requires it).
                            reasoning.push_str(&text);
                            let _ = event_tx.send(AgentEvent::Thinking { text }).await;
                        }
                        ProviderEvent::Text { delta } => {
                            assistant_text.push_str(&delta);
                            let _ = event_tx.send(AgentEvent::Text { delta }).await;
                        }
                        ProviderEvent::ToolUse { id, name, args } => {
                            pending_tools.push((id, name, args));
                        }
                        ProviderEvent::HostedCall { name, args, reply } => {
                            hosts = true;
                            waiting.push_back(HostedCall {
                                id: format!("hosted-{}", ulid::Ulid::new()),
                                name,
                                args: if args.is_null() {
                                    serde_json::json!({})
                                } else {
                                    args
                                },
                                reply,
                                text: std::mem::take(&mut assistant_text),
                                reasoning: std::mem::take(&mut reasoning),
                            });
                        }
                        ProviderEvent::Error { message } => {
                            error.get_or_insert_with(|| message.clone());
                            if let Some(l) = log {
                                l.write(LogEvent::Error { message: &message }).await.ok();
                            }
                            let _ = event_tx
                                .send(AgentEvent::Error {
                                    message: message.clone(),
                                })
                                .await;
                        }
                        ProviderEvent::Done => return true,
                    }
                    false
                };
                if open.alongside(handle).await {
                    break;
                }
            }
            // The stream is over, so nobody waits for a hosted call any more. The
            // open one is told and says how far it got; its answer is dropped.
            if !cancelled {
                stream_over.cancel();
            }
            if open.is_open() {
                let (call, output) = open.finished().await;
                hosted.push(call.result(&output));
            }
            for mut call in waiting {
                call.record(&mut hosted, log).await;
                hosted.push(call.result(&ToolOutput::err(if cancelled {
                    CANCELLED_TOOL_OUTPUT
                } else {
                    NOT_STARTED_TOOL_OUTPUT
                })));
            }
            drop(open);
            // Release the borrow on `self.provider` (and end the response body
            // read when the drain was cut short by a cancellation).
            drop(stream);

            // The unfinished answer is dropped and leaves no trace in the
            // history: the sub-agent, or this agent if the hand-over fails,
            // asks the model again from the last complete state.
            if moving {
                // What was shown of it ends here, so the next message starts on
                // a line of its own.
                if !assistant_text.is_empty() && !assistant_text.ends_with('\n') {
                    let _ = event_tx.send(AgentEvent::Text { delta: "\n".into() }).await;
                }
                continue;
            }
            iteration += 1;
            self.history.append(&mut hosted);

            // Record the assistant turn (with the tool calls it made) BEFORE
            // any ToolResult is appended. A tool-only turn has empty text but
            // must still produce an assistant message carrying `tool_calls`,
            // otherwise the following `tool` message has no qualifying
            // predecessor and OpenAI-shaped providers (DeepSeek via opencode)
            // reject the next request with HTTP 400. Build from a borrow —
            // `pending_tools` is moved by the tool-execution loop below.
            let tool_calls: Vec<ToolCall> = pending_tools
                .iter()
                .map(|(id, name, args)| ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: args.clone(),
                })
                .collect();

            let reasoning_content = if reasoning.is_empty() {
                None
            } else {
                Some(reasoning.clone())
            };

            if !assistant_text.is_empty() || !tool_calls.is_empty() || reasoning_content.is_some() {
                if let Some(l) = log {
                    l.write(LogEvent::Assistant {
                        text: &assistant_text,
                    })
                    .await
                    .ok();
                }
                self.history.push(Message::Assistant {
                    content: assistant_text.clone(),
                    tool_calls,
                    reasoning_content,
                });
            }

            // Cancelled mid-stream: the partial assistant message is kept (the
            // next prompt continues from there), but every tool call it made
            // still needs a result before the history can be sent again.
            if cancelled {
                return self.finish_cancelled(event_tx, log, &pending_tools).await;
            }

            if error.is_some() || pending_tools.is_empty() {
                if let Some(message) = error {
                    // The answer broke off, perhaps in the middle of its calls,
                    // so none is run. They stay in the history like those of a
                    // cancelled turn, and need a result for the same reason.
                    self.history
                        .extend(failed_tool_results(&pending_tools, BROKEN_OFF_TOOL_OUTPUT));
                    self.outcome = TurnOutcome::Failed { message };
                }
                crate::ipc::registry::clear_turn_state(&self.registry_dir, &self.id).await;
                let _ = event_tx.send(AgentEvent::Done).await;
                return Ok(());
            }

            // Tool execution. Index-based so a cancellation can hand the calls
            // that were never executed to `finish_cancelled`.
            let mut next_tool = 0usize;
            while next_tool < pending_tools.len() {
                if self.cancel.is_cancelled() {
                    let unresolved = pending_tools[next_tool..].to_vec();
                    return self.finish_cancelled(event_tx, log, &unresolved).await;
                }
                // Between two calls everything started is finished, and what is
                // left of the batch can still go to the sub-agent.
                if self
                    .try_hand_over(event_tx, log, own, &pending_tools[next_tool..])
                    .await?
                {
                    return Ok(());
                }
                let (id, name, args) = pending_tools[next_tool].clone();
                next_tool += 1;
                let mut asked_before = false;
                let end = loop {
                    let end = self
                        .run_call(
                            &scope,
                            &name,
                            &args,
                            asked_before,
                            self.hand_over.offered(own),
                            std::future::pending(),
                        )
                        .await;
                    if !matches!(end, CallEnd::Moving) {
                        break end;
                    }
                    if self
                        .try_hand_over(event_tx, log, own, &pending_tools[next_tool - 1..])
                        .await?
                    {
                        return Ok(());
                    }
                    // The work stays here, so the question is asked again.
                    asked_before = true;
                };
                let CallEnd::Finished(result) = end else {
                    let unresolved = pending_tools[next_tool - 1..].to_vec();
                    return self.finish_cancelled(event_tx, log, &unresolved).await;
                };
                self.history.push(Message::ToolResult {
                    tool_use_id: id,
                    content: result.content,
                    is_error: !result.ok,
                });
            }
            // Call provider again with tool results
        }
        const LIMIT: &str = "max tool-use iterations reached";
        self.outcome = TurnOutcome::Failed {
            message: LIMIT.into(),
        };
        crate::ipc::registry::clear_turn_state(&self.registry_dir, &self.id).await;
        let _ = event_tx
            .send(AgentEvent::Info {
                message: LIMIT.into(),
            })
            .await;
        let _ = event_tx.send(AgentEvent::Done).await;
        Ok(())
    }

    /// Take one tool call from its announcement to its result: `[permissions]`,
    /// approval, the run, and the events and log lines of each. The history is
    /// the caller's.
    ///
    /// `moving` closes an open question, `withdrawn` also abandons a running
    /// tool. `asked_before` is for a call that ended as [`CallEnd::Moving`] and
    /// stays here after all: only its question is repeated.
    async fn run_call(
        &self,
        scope: &CallScope<'_>,
        name: &str,
        args: &Value,
        asked_before: bool,
        moving: impl Future<Output = ()>,
        withdrawn: impl Future<Output = ()>,
    ) -> CallEnd {
        tokio::pin!(withdrawn);
        let ask = if asked_before {
            true
        } else {
            // The row says which call is running: the name joins the
            // elapsed time the parent composes at its beat.
            crate::ipc::registry::set_turn_state(
                &self.registry_dir,
                &self.id,
                Some(&format!("tool {name}")),
            )
            .await;
            let _ = scope
                .event_tx
                .send(AgentEvent::ToolCall {
                    name: name.to_string(),
                    args: args.clone(),
                })
                .await;
            if let Some(l) = scope.log {
                l.write(LogEvent::ToolCall { name, args }).await.ok();
            }

            // `[permissions]` decides before approval does. A `deny` is
            // final: it is not offered to the user, and `auto_approve`
            // is never consulted, because a deny a flag can switch off is
            // not a deny. An `allow` skips the prompt; `Ask` — which is
            // what an unconfigured section always returns — falls through
            // to exactly the approval flow that was here before.
            let skip_approval = match self.permissions.decide(name, args) {
                crate::permissions::Decision::Deny(rule) => {
                    let output =
                        ToolOutput::err(format!("denied by permission rule: {}", rule.raw));
                    return finish_call(scope, name, output).await;
                }
                crate::permissions::Decision::Allow(rule) => {
                    // Which rule skipped the prompt is the first question
                    // asked when a call runs that was expected to stop.
                    tracing::debug!(
                        target: "permissions",
                        tool = %name,
                        rule = %rule.raw,
                        "allowed without approval"
                    );
                    true
                }
                crate::permissions::Decision::Ask => false,
            };

            // In a sub-agent neither an allow rule nor auto-approval settles
            // it. It reads the configuration when it starts, perhaps long
            // after the main agent did, and a rule added meanwhile, maybe by
            // a tool, must not take effect in the middle of a session.
            self.to_main.is_some() || !(skip_approval || self.auto_approve.load(Ordering::SeqCst))
        };
        if ask {
            let approved = tokio::select! {
                biased;
                // Dropping the question closes it on the screen.
                _ = moving => return CallEnd::Moving,
                _ = &mut withdrawn => return CallEnd::Withdrawn,
                approved = request_approval(
                    self.approval_tx.as_ref(),
                    name.to_string(),
                    args.clone(),
                    &self.cancel,
                ) => approved,
            };
            if !approved {
                let output = ToolOutput::err("user denied tool execution");
                return finish_call(scope, name, output).await;
            }
        }

        // An invocation abandoned because the user cancelled while it was
        // running is bounded by the tool's own timeout.
        let output = match self.tools.get(name) {
            Some(tool) => tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return CallEnd::Cancelled,
                _ = &mut withdrawn => return CallEnd::Withdrawn,
                r = tool.invoke(args.clone(), &scope.ctx) => r.unwrap_or_else(|e| {
                    ToolOutput::err(format!("tool {name} error: {e}"))
                }),
            },
            None => ToolOutput::err(format!("tool not found: {name}")),
        };
        finish_call(scope, name, output).await
    }

    /// Run a call of a backend that has its own agent loop. It is given up when
    /// the backend drops the receiver of the answer or `stream_over` is raised.
    async fn run_hosted(
        &self,
        scope: &CallScope<'_>,
        mut call: HostedCall,
        stream_over: &CancelToken,
    ) -> (HostedCall, ToolOutput) {
        let reply = &mut call.reply;
        let withdrawn = async {
            tokio::select! {
                _ = reply.closed() => {}
                _ = stream_over.cancelled() => {}
            }
        };
        let end = self
            .run_call(
                scope,
                &call.name,
                &call.args,
                false,
                std::future::pending(),
                withdrawn,
            )
            .await;
        let given_up = match end {
            CallEnd::Finished(output) => {
                // The model goes on in the same turn, perhaps for minutes.
                crate::ipc::registry::set_turn_state(&self.registry_dir, &self.id, Some("working"))
                    .await;
                return (call, output);
            }
            CallEnd::Withdrawn => WITHDRAWN_TOOL_OUTPUT,
            CallEnd::Cancelled | CallEnd::Moving => CANCELLED_TOOL_OUTPUT,
        };
        report_result(scope.event_tx, scope.log, &call.name, false, given_up).await;
        (call, ToolOutput::err(given_up))
    }

    /// Move the turn to a sub-agent if the user asked for it. `not_run` are the
    /// calls of the current batch that were never started.
    ///
    /// Returns whether the turn has ended here: because the sub-agent has it,
    /// because it was cancelled meanwhile, or because nobody can tell whether
    /// the sub-agent has it. `false` means the turn goes on in this agent.
    async fn try_hand_over(
        &mut self,
        event_tx: &mpsc::Sender<AgentEvent>,
        log: Option<&ConversationLog>,
        own: usize,
        not_run: &[(String, String, Value)],
    ) -> Result<bool> {
        let Some(HandOverRequest {
            mut child,
            child_prompt,
            news,
            ..
        }) = self.hand_over.take(own)
        else {
            return Ok(false);
        };
        let label = child.label();
        let prompt = IpcMessage::Prompt {
            from: self.id.clone(),
            from_name: None,
            text: hand_over::continuation_prompt(&hand_over::Continuation {
                parent: &self.id,
                history: &self.history,
                child_prompt: child_prompt.as_deref(),
                not_run,
            }),
            reply_to: None,
        };
        let sent = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => None,
            sent = crate::ipc::client::deliver(
                &child.entry().socket,
                &prompt,
                hand_over::DELIVERY_LIMIT,
            ) => Some(sent),
        };
        // The one point that decides: a cancellation seen up to here wins over
        // the sub-agent's confirmation.
        let cancelled = self.cancel.is_cancelled();
        match sent {
            Some(Delivery::Accepted) if !cancelled => {
                child.keep();
                let message = format!(
                    "moved to the sub-agent {label}: it goes on from here and reports back. It \
                     runs tools without asking; [permissions] deny rules still apply"
                );
                self.leave_turn_to(
                    event_tx,
                    log,
                    not_run,
                    &label,
                    hand_over::moved_note(&label),
                    message,
                )
                .await;
                let _ = news.send(HandOverNews::Moved { child: label });
                let _ = event_tx.send(AgentEvent::Done).await;
                Ok(true)
            }
            Some(Delivery::Refused(why)) if !cancelled => {
                let _ = news.send(HandOverNews::Unused {
                    child: Box::new(child),
                    why: "it did not take the work".to_string(),
                });
                let _ = event_tx
                    .send(AgentEvent::Info {
                        message: format!(
                            "the sub-agent {label} did not take the work ({why}); the turn goes on here"
                        ),
                    })
                    .await;
                Ok(false)
            }
            Some(Delivery::Unknown(why)) if !cancelled => {
                let _ = event_tx
                    .send(AgentEvent::Info {
                        message: format!(
                            "the sub-agent {label} did not confirm the work ({why}); stopping it first"
                        ),
                    })
                    .await;
                let ended = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => None,
                    ended = child.end() => Some(ended),
                };
                match ended {
                    None => {
                        let _ = news.send(HandOverNews::Unused {
                            child: Box::new(child),
                            why: "the turn was cancelled".to_string(),
                        });
                        self.finish_cancelled(event_tx, log, not_run).await?;
                        Ok(true)
                    }
                    Some(true) => {
                        let _ = news.send(HandOverNews::Settled);
                        let _ = event_tx
                            .send(AgentEvent::Info {
                                message: format!("{label} has ended; the turn goes on here"),
                            })
                            .await;
                        Ok(false)
                    }
                    Some(false) => {
                        let message = format!(
                            "{label} could not be stopped and may have the work; the turn ends here \
                             so that it is not done twice. Look at pid {} before asking again",
                            child.entry().pid
                        );
                        self.leave_turn_to(
                            event_tx,
                            log,
                            not_run,
                            &label,
                            hand_over::uncertain_note(&label),
                            message,
                        )
                        .await;
                        let _ = news.send(HandOverNews::Settled);
                        let _ = event_tx.send(AgentEvent::Done).await;
                        Ok(true)
                    }
                }
            }
            _ => {
                let _ = news.send(HandOverNews::Unused {
                    child: Box::new(child),
                    why: "the turn was cancelled".to_string(),
                });
                self.finish_cancelled(event_tx, log, not_run).await?;
                Ok(true)
            }
        }
    }

    /// Close this agent's side of a turn that a sub-agent has: every call gets
    /// a result, so the history stays a valid request, and `note` keeps the
    /// model from doing the work again. The caller emits the `Done`.
    async fn leave_turn_to(
        &mut self,
        event_tx: &mpsc::Sender<AgentEvent>,
        log: Option<&ConversationLog>,
        not_run: &[(String, String, Value)],
        child: &str,
        note: String,
        message: String,
    ) {
        for (id, _name, _args) in not_run {
            self.history.push(Message::ToolResult {
                tool_use_id: id.clone(),
                content: hand_over::not_run_output(child),
                is_error: true,
            });
        }
        if let Some(l) = log {
            l.write(LogEvent::System { message: &note }).await.ok();
        }
        self.history.push(Message::Assistant {
            content: note,
            tool_calls: Vec::new(),
            reasoning_content: None,
        });
        crate::ipc::registry::clear_turn_state(&self.registry_dir, &self.id).await;
        let _ = event_tx.send(AgentEvent::Info { message }).await;
    }

    /// Close out a cancelled turn: give every tool call that never produced a
    /// result the `cancelled by user` placeholder (so the history stays a valid
    /// request), clear the registry's turn state, then emit exactly one
    /// terminal `Done` preceded by an `Info`.
    /// Never fails — the agent task stays alive for the next input.
    async fn finish_cancelled(
        &mut self,
        event_tx: &mpsc::Sender<AgentEvent>,
        log: Option<&ConversationLog>,
        unresolved: &[(String, String, Value)],
    ) -> Result<()> {
        for (_id, name, _args) in unresolved {
            report_result(event_tx, log, name, false, CANCELLED_TOOL_OUTPUT).await;
        }
        self.history.extend(cancel_tool_results(unresolved));
        self.outcome = TurnOutcome::Cancelled;
        crate::ipc::registry::clear_turn_state(&self.registry_dir, &self.id).await;
        let _ = event_tx
            .send(AgentEvent::Info {
                message: CANCELLED_TOOL_OUTPUT.into(),
            })
            .await;
        let _ = event_tx.send(AgentEvent::Done).await;
        // The unwind has fully landed (all await points of this turn were
        // observed before this terminal). Clear the flag so the NEXT
        // dequeued prompt — a peer prompt's, typically — is not refused by
        // a cancellation the user aimed at THIS turn only: the manual
        // branch (which resets at entry) was otherwise the one path that
        // unstuck the session.
        self.cancel.reset();
        Ok(())
    }

    /// Hybrid history-window management (opt-in `[history]`). When the
    /// estimated context exceeds `max_context_tokens`, summarize the old span
    /// via the LLM into one system message; if still over budget, drop the
    /// oldest old-span messages. Best-effort: any summarization failure
    /// degrades to drop-only and never fails the turn. The leading
    /// system/persona prefix and the most recent `keep_recent_turns` are
    /// always preserved verbatim.
    ///
    /// A cancellation or a hand-over does not wait for the summary; the history
    /// is then left as it was.
    async fn maybe_compact_history(&mut self, event_tx: &mpsc::Sender<AgentEvent>, own: usize) {
        let max = self.config.history.max_context_tokens;
        let keep = self.config.history.keep_recent_turns;
        if crate::history::estimate_tokens(&self.history) <= max {
            return;
        }
        let span = match crate::history::old_span(&self.history, keep) {
            Some(s) if s.start < s.end => s,
            _ => return,
        };

        // Clone the old span out so the provider call does not borrow history.
        let transcript = crate::history::render_transcript(&self.history[span.clone()]);
        let n_old = span.len();
        let summ_msgs = vec![
            Message::System {
                content: "You are a summarizer. Condense the conversation excerpt into a \
                          compact summary that preserves facts, decisions, file paths, \
                          identifiers, and open tasks. Output only the summary."
                    .to_string(),
            },
            Message::User {
                content: format!("Summarize this earlier conversation excerpt:\n\n{transcript}"),
            },
        ];

        let summarize = async {
            let mut summary = String::new();
            if let Ok(mut stream) = self.provider.complete_stream(&summ_msgs, &[]).await {
                while let Some(ev) = stream.next().await {
                    match ev {
                        ProviderEvent::Text { delta } => summary.push_str(&delta),
                        ProviderEvent::Done | ProviderEvent::Error { .. } => break,
                        _ => {}
                    }
                }
            }
            summary
        };
        let interruptible = self.provider.turn_can_move();
        let summary = tokio::select! {
            biased;
            _ = self.cancel.cancelled(), if interruptible => return,
            _ = self.hand_over.offered(own), if interruptible => return,
            summary = summarize => summary,
        };
        let summary = summary.trim().to_string();

        if !summary.is_empty() {
            let replacement = Message::System {
                content: format!(
                    "{}{n_old} earlier message(s)]\n{summary}",
                    crate::history::SUMMARY_LEAD
                ),
            };
            self.history
                .splice(span.clone(), std::iter::once(replacement));
            let _ = event_tx
                .send(AgentEvent::Info {
                    message: format!("history compacted: {n_old} message(s) summarized"),
                })
                .await;
        }

        // Still over budget → drop oldest eligible messages one at a time.
        let mut dropped = 0usize;
        while crate::history::estimate_tokens(&self.history) > max {
            match crate::history::old_span(&self.history, keep) {
                Some(s) if s.start < s.end => {
                    self.history.remove(s.start);
                    dropped += 1;
                }
                _ => break,
            }
        }
        if dropped > 0 {
            let _ = event_tx
                .send(AgentEvent::Info {
                    message: format!("history compacted: {dropped} oldest message(s) dropped"),
                })
                .await;
        }

        // Last resort: the kept tail itself over the budget — a single huge
        // ToolResult (a full debug log one tool call returned) can exceed the
        // provider's whole context window on its own, and neither the
        // summarize nor the drop above may touch the tail (the
        // keep_recent_turns contract). Truncate that one message's content to
        // fit the remainder of the budget: the turn then fits, the tool result
        // is still present (its head), and nothing else moves. Applies only
        // when `[history] enabled` — this whole pass is opt-in.
        if crate::history::estimate_tokens(&self.history) > max {
            // A single result may consume at most half of the configured
            // token budget: half of the tokens, in weighted characters
            // (tokens ≈ weighted chars / 4 — the same rule the counting
            // walks). `saturating_mul` keeps an extreme `max_context_tokens`
            // from wrapping. A result over the cutoff is cut, a result at
            // or under it is left alone.
            let budget_chars = max.saturating_mul(4) / 2;
            let before = crate::history::estimate_tokens(&self.history);
            crate::history::truncate_tail_tool_results(&mut self.history, keep, budget_chars);
            if crate::history::estimate_tokens(&self.history) < before {
                let _ = event_tx
                    .send(AgentEvent::Info {
                        message:
                            "history compacted: oversized tool result(s) in the kept window truncated"
                                .to_string(),
                    })
                    .await;
            }
        }
    }
}

/// Log and show the result of a tool call.
async fn report_result(
    event_tx: &mpsc::Sender<AgentEvent>,
    log: Option<&ConversationLog>,
    name: &str,
    ok: bool,
    output: &str,
) {
    if let Some(l) = log {
        l.write(LogEvent::ToolResult { name, ok, output })
            .await
            .ok();
    }
    let _ = event_tx
        .send(AgentEvent::ToolResult {
            name: name.to_string(),
            ok,
            output: output.to_string(),
        })
        .await;
}

async fn finish_call(scope: &CallScope<'_>, name: &str, output: ToolOutput) -> CallEnd {
    report_result(scope.event_tx, scope.log, name, output.ok, &output.content).await;
    CallEnd::Finished(output)
}

/// Send an approval request to the REPL input loop and wait for a response.
///
/// - `approval_tx` is `None` (tests or no approval handler connected): return `false` for safety.
/// - Send fails (input loop already terminated): `false`.
/// - oneshot receive fails (input loop discarded state): `false`.
///
/// Direct `std::io::stdin().read_line()` is prohibited because it competes with tokio's
/// stdin reader, causing the approval `y` input to be misattributed.
async fn request_approval(
    approval_tx: Option<&mpsc::Sender<ApprovalRequest>>,
    tool_name: String,
    args: Value,
    cancel: &CancelToken,
) -> bool {
    let Some(tx) = approval_tx else {
        return false;
    };
    let (resp_tx, resp_rx) = oneshot::channel::<Verdict>();
    let req = ApprovalRequest {
        asker: None,
        tool_name,
        args,
        response: resp_tx,
    };
    if tx.send(req).await.is_err() {
        return false;
    }
    // The wait is cancellable on purpose. A request nobody can answer (the
    // interactive session left unattended mid-turn) otherwise wedges the turn
    // — and, because the agent's input is strictly serial, every input queued
    // behind it never processes at all. On a raised cancellation the call is
    // denied and the turn unwinds through the normal cancelled path, which
    // frees the queue.
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        r = resp_rx => matches!(r, Ok(Verdict::Yes)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tokio::sync::mpsc;

    use crate::ai::testing::MockProvider;
    use crate::config::Config;
    use crate::persona::Persona;
    use crate::tools::ToolRegistry;

    /// Verify the read→LLM feedback path: a `read` tool call returns the file
    /// content as the `AgentEvent::ToolResult` output. Combined with the
    /// tool-use cycle test below (which proves `process_turn()` pushes each
    /// `ToolResult` into `self.history` and re-sends history on the next
    /// provider call), this confirms the read file content reaches the LLM.
    #[tokio::test]
    async fn read_tool_result_carries_file_content() {
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(b"READABLE_MARKER_42\n").unwrap();
        let path = tmp.path().to_str().unwrap().to_string();

        let scripts = vec![
            vec![
                ProviderEvent::ToolUse {
                    id: "call-1".into(),
                    name: "read".into(),
                    args: serde_json::json!({ "file_path": path }),
                },
                ProviderEvent::Done,
            ],
            vec![ProviderEvent::Done],
        ];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = build_test_agent(scripts, history);
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::UserPrompt("read it".into()))
            .await
            .unwrap();

        let mut saw_read_result = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::ToolResult { name, ok, output } if name == "read" => {
                    assert!(ok, "read tool failed: {output}");
                    assert!(
                        output.contains("READABLE_MARKER_42"),
                        "read content not in tool result: {output}"
                    );
                    saw_read_result = true;
                }
                AgentEvent::Done => break,
                _ => {}
            }
        }
        assert!(saw_read_result, "read ToolResult event never arrived");

        drop(in_tx);
        let _ = handle.await;
    }

    // --- Cancellation (Esc during a turn) ---

    #[test]
    fn cancel_tool_results_fills_every_unresolved_call() {
        let unresolved = vec![
            (
                "call-1".to_string(),
                "bash".to_string(),
                serde_json::json!({}),
            ),
            (
                "call-2".to_string(),
                "read".to_string(),
                serde_json::json!({}),
            ),
        ];
        let msgs = cancel_tool_results(&unresolved);
        assert_eq!(msgs.len(), 2);
        for (msg, (id, _, _)) in msgs.iter().zip(unresolved.iter()) {
            match msg {
                Message::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    assert_eq!(tool_use_id, id);
                    assert_eq!(content, "cancelled by user");
                    assert!(is_error);
                }
                other => panic!("expected a ToolResult, got {other:?}"),
            }
        }
    }

    #[test]
    fn cancel_tool_results_on_empty_input_is_empty() {
        assert!(cancel_tool_results(&[]).is_empty());
    }

    #[tokio::test]
    async fn cancelled_token_resolves_even_when_raised_before_the_await() {
        let token = CancelToken::default();
        assert!(!token.is_cancelled());
        token.cancel();
        assert!(token.is_cancelled());
        tokio::time::timeout(std::time::Duration::from_secs(1), token.cancelled())
            .await
            .expect("cancelled() must resolve immediately when already cancelled");
        token.reset();
        assert!(!token.is_cancelled());
    }

    /// Cancelling while a tool is running abandons the invocation, gives the
    /// call a `cancelled by user` result (so the history stays a valid request),
    /// and ends the turn with exactly one `Done`.
    #[tokio::test]
    async fn cancel_during_tool_call_ends_turn_with_well_formed_history() {
        let scripts = vec![vec![
            ProviderEvent::ToolUse {
                id: "call-1".into(),
                name: "bash".into(),
                args: serde_json::json!({ "command": "sleep 20" }),
            },
            ProviderEvent::Done,
        ]];
        let mut agent = build_test_agent(
            scripts,
            Agent::build_initial_history(&Persona::builtin_default()),
        );
        agent.history.push(Message::User {
            content: "run it".into(),
        });
        let token = agent.cancel.clone();

        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);
        // Cancel as soon as the tool call starts, then collect the rest.
        let collector = tokio::spawn(async move {
            let mut events = Vec::new();
            while let Some(ev) = ev_rx.recv().await {
                let is_tool_call = matches!(ev, AgentEvent::ToolCall { .. });
                let is_done = matches!(ev, AgentEvent::Done);
                events.push(ev);
                if is_tool_call {
                    token.cancel();
                }
                if is_done {
                    break;
                }
            }
            events
        });

        let started = std::time::Instant::now();
        agent.process_turn(&ev_tx, None, 1).await.unwrap();
        let elapsed = started.elapsed();
        drop(ev_tx);
        let events = collector.await.unwrap();

        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "the running tool should be abandoned, not awaited (took {elapsed:?})"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, AgentEvent::Done))
                .count(),
            1,
            "a cancelled turn emits exactly one Done"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::ToolResult { ok: false, output, .. } if output == "cancelled by user"
            )),
            "the abandoned call should report a cancelled tool result: {events:?}"
        );

        // Every tool call of the assistant message has a matching result.
        let calls: Vec<String> = agent
            .history
            .iter()
            .flat_map(|m| match m {
                Message::Assistant { tool_calls, .. } => {
                    tool_calls.iter().map(|c| c.id.clone()).collect()
                }
                _ => Vec::new(),
            })
            .collect();
        let results: Vec<String> = agent
            .history
            .iter()
            .filter_map(|m| match m {
                Message::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(calls, vec!["call-1".to_string()]);
        assert_eq!(results, calls, "each tool call must have a result");
    }

    /// A cancellation raised while the agent is idle (e.g. `/cancel` typed at
    /// the prompt) must not cancel the next turn.
    #[tokio::test]
    async fn cancel_raised_while_idle_does_not_cancel_the_next_turn() {
        let scripts = vec![vec![
            ProviderEvent::Text {
                delta: "answer".into(),
            },
            ProviderEvent::Done,
        ]];
        let mut agent = build_test_agent(
            scripts,
            Agent::build_initial_history(&Persona::builtin_default()),
        );
        agent.history.push(Message::User {
            content: "hello".into(),
        });
        agent.cancel.cancel();

        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);
        agent.process_turn(&ev_tx, None, 1).await.unwrap();
        drop(ev_tx);

        let mut text = String::new();
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::Text { delta } => text.push_str(&delta),
                AgentEvent::Info { message } => {
                    assert_ne!(
                        message, "cancelled by user",
                        "the turn must not be cancelled"
                    )
                }
                _ => {}
            }
        }
        assert_eq!(text, "answer");
        assert!(
            !agent.cancel.is_cancelled(),
            "the turn start clears the flag"
        );
    }

    // --- Turn boundary (progress indicator) ---

    #[tokio::test]
    async fn a_turn_opens_with_exactly_one_turn_start_event() {
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = build_test_agent(
            vec![vec![
                ProviderEvent::Text {
                    delta: "answer".into(),
                },
                ProviderEvent::Done,
            ]],
            history,
        );
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::UserPrompt("what is this?".into()))
            .await
            .unwrap();

        // The first event of the turn, and exactly one per turn.
        let first = ev_rx.recv().await.expect("an event is expected");
        assert!(
            matches!(first, AgentEvent::TurnStart),
            "TurnStart must come first, got {first:?}"
        );
        let mut starts = 0;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::TurnStart => starts += 1,
                AgentEvent::Done => break,
                _ => {}
            }
        }
        assert_eq!(starts, 0, "exactly one TurnStart per turn");

        drop(in_tx);
        let _ = handle.await;
    }

    /// History compaction at the start of a peer's turn shrinks the history
    /// below the prompt's former index. The reply must still be the turn's own
    /// answer — before, the reply slice panicked, the agent loop ended without
    /// a word, and every later prompt was acknowledged and never processed.
    #[tokio::test]
    async fn a_turn_whose_history_was_compacted_still_replies() {
        let mut history = Agent::build_initial_history(&Persona::builtin_default());
        for i in 0..20 {
            history.push(Message::User {
                content: format!("question {i} {}", "x".repeat(2000)),
            });
            history.push(Message::Assistant {
                content: format!("answer {i} {}", "y".repeat(2000)),
                tool_calls: vec![],
                reasoning_content: Default::default(),
            });
        }
        let mut agent = build_test_agent(
            vec![
                vec![
                    ProviderEvent::Text {
                        delta: "a summary".into(),
                    },
                    ProviderEvent::Done,
                ],
                vec![
                    ProviderEvent::Text {
                        delta: "the reply".into(),
                    },
                    ProviderEvent::Done,
                ],
            ],
            history,
        );
        agent.config.history.enabled = true;
        agent.config.history.max_context_tokens = 1000;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("reply.sock");
        let mut server = crate::ipc::server::IpcServer::bind(socket.clone())
            .await
            .unwrap();
        let mut replies = server.take_rx().unwrap();
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(256);
        tokio::spawn(async move { while ev_rx.recv().await.is_some() {} });
        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: None,
                text: "go".into(),
                reply_to: Some(socket),
            })
            .await
            .unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), replies.recv())
            .await
            .expect("a reply arrives");
        match reply {
            Some(crate::ipc::IpcMessage::PromptReply { text, .. }) => {
                assert_eq!(text, "the reply")
            }
            other => panic!("unexpected reply: {other:?}"),
        }
        drop(in_tx);
        handle.await.expect("the agent loop did not panic").unwrap();
    }

    /// A long session compacts many times. The summaries earlier compactions
    /// left behind are history, not the persona: a later compaction folds or
    /// drops them, so the history comes back under the budget instead of
    /// growing one summary per compaction past the provider's window.
    #[tokio::test]
    async fn earlier_summaries_do_not_pin_the_history_over_budget() {
        let mut history = vec![Message::System {
            content: "persona".into(),
        }];
        for i in 0..40 {
            history.push(Message::System {
                content: format!(
                    "{}{} earlier message(s)]\n{}",
                    crate::history::SUMMARY_LEAD,
                    i + 1,
                    "x".repeat(400)
                ),
            });
        }
        for i in 0..6 {
            history.push(Message::User {
                content: format!("u{i}"),
            });
        }
        // The summarizer answers nothing: the drop pass alone must suffice.
        let mut agent = build_test_agent(vec![vec![ProviderEvent::Done]], history);
        agent.config.history.enabled = true;
        agent.config.history.max_context_tokens = 1000;
        assert!(crate::history::estimate_tokens(&agent.history) > 1000);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(64);
        tokio::spawn(async move { while ev_rx.recv().await.is_some() {} });
        agent.maybe_compact_history(&ev_tx, 1).await;
        assert!(crate::history::estimate_tokens(&agent.history) <= 1000);
        assert!(matches!(
            &agent.history[0],
            Message::System { content } if content == "persona"
        ));
    }

    fn build_test_agent(scripts: Vec<Vec<ProviderEvent>>, history: Vec<Message>) -> Agent {
        build_test_agent_with_cancel(scripts, history).0
    }

    fn build_test_agent_with_cancel(
        scripts: Vec<Vec<ProviderEvent>>,
        history: Vec<Message>,
    ) -> (Agent, Arc<CancelToken>) {
        let cfg: Config = toml::from_str(crate::config::tests_default_config()).unwrap();
        let tools = ToolRegistry::build(&cfg, None, None);
        let cancel = Arc::new(CancelToken::default());
        let agent = Agent {
            id: AgentId::new(),
            group: None,
            persona: Persona::builtin_default(),
            provider: Box::new(MockProvider::new(scripts)),
            tools,
            ancestors: Vec::new(),
            config: cfg,
            config_source: crate::config::ConfigSource::default(),
            registry_dir: PathBuf::from("/tmp/agent-cli-tests"),
            log: None,
            auto_approve: Arc::new(AtomicBool::new(true)),
            permissions: Arc::new(crate::permissions::Ruleset::default()),
            cancel: cancel.clone(),
            hand_over: Arc::default(),
            stopping: Arc::new(AtomicBool::new(false)),
            exit_when_idle: false,
            approval_tx: None,
            to_main: None,
            history,
            outcome: TurnOutcome::Answered,
        };
        (agent, cancel)
    }

    // --- Cancelling before the start, and moving a turn (`/background`) ---

    /// One provider call of a [`StepProvider`].
    enum Step {
        /// The whole answer.
        Answer(Vec<ProviderEvent>),
        /// These events, then nothing: an answer that is still being written.
        Unfinished(Vec<ProviderEvent>),
        /// The response headers never arrive.
        Silent,
        /// The request itself fails.
        Refused(&'static str),
        /// What the test sends, when it sends it: a backend with an agent loop
        /// of its own, whose turn cannot move.
        Live(mpsc::UnboundedReceiver<ProviderEvent>),
    }

    /// Plays its steps and records the messages of every call.
    #[derive(Clone, Default)]
    struct StepProvider {
        steps: Arc<std::sync::Mutex<std::collections::VecDeque<Step>>>,
        calls: Arc<std::sync::Mutex<Vec<Vec<Message>>>>,
        called: Arc<Notify>,
        /// The number of calls made before each `reset_conversation`.
        resets: Arc<std::sync::Mutex<Vec<usize>>>,
        own_loop: bool,
    }

    impl StepProvider {
        fn new(steps: Vec<Step>) -> Self {
            Self {
                own_loop: steps.iter().any(|s| matches!(s, Step::Live(_))),
                steps: Arc::new(std::sync::Mutex::new(steps.into())),
                ..Self::default()
            }
        }

        fn calls(&self) -> Vec<Vec<Message>> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl Provider for StepProvider {
        fn name(&self) -> &'static str {
            "steps"
        }
        fn capabilities(&self) -> crate::ai::Capabilities {
            Default::default()
        }
        fn model(&self) -> &str {
            "steps"
        }
        fn turn_can_move(&self) -> bool {
            !self.own_loop
        }
        async fn reset_conversation(&self) {
            let calls = self.calls.lock().unwrap().len();
            self.resets.lock().unwrap().push(calls);
        }
        async fn complete_stream(
            &self,
            messages: &[Message],
            _tools: &[crate::ai::ToolSpec],
        ) -> Result<crate::ai::EventStream<'_>> {
            self.calls.lock().unwrap().push(messages.to_vec());
            let step = self.steps.lock().unwrap().pop_front();
            self.called.notify_one();
            match step {
                Some(Step::Answer(events)) => Ok(Box::pin(futures::stream::iter(events))),
                Some(Step::Unfinished(events)) => Ok(Box::pin(
                    futures::stream::iter(events).chain(futures::stream::pending()),
                )),
                Some(Step::Live(mut rx)) => Ok(Box::pin(futures::stream::poll_fn(move |cx| {
                    rx.poll_recv(cx)
                }))),
                Some(Step::Silent) => std::future::pending().await,
                Some(Step::Refused(why)) => Err(crate::error::AppError::Other(why.into())),
                None => Ok(Box::pin(futures::stream::iter([ProviderEvent::Done]))),
            }
        }
    }

    fn text(delta: &str) -> ProviderEvent {
        ProviderEvent::Text {
            delta: delta.into(),
        }
    }

    fn bash(id: &str, command: &str) -> ProviderEvent {
        ProviderEvent::ToolUse {
            id: id.into(),
            name: "bash".into(),
            args: serde_json::json!({ "command": command }),
        }
    }

    /// Every tool call has exactly one result behind it, and no result lacks
    /// its call: what the providers require of a request.
    fn assert_valid_request(messages: &[Message]) {
        let mut open: Vec<String> = Vec::new();
        for m in messages {
            match m {
                Message::ToolResult { tool_use_id, .. } => {
                    let at = open.iter().position(|id| id == tool_use_id);
                    open.remove(at.expect("a result without its call"));
                }
                other => {
                    assert!(open.is_empty(), "calls without a result: {open:?}");
                    if let Message::Assistant { tool_calls, .. } = other {
                        open = tool_calls.iter().map(|c| c.id.clone()).collect();
                    }
                }
            }
        }
        assert!(open.is_empty(), "calls without a result: {open:?}");
    }

    /// A running agent with everything a test of its turns needs.
    struct TurnRig {
        provider: StepProvider,
        cancel: Arc<CancelToken>,
        slot: Arc<HandOverSlot>,
        input: mpsc::Sender<AgentInput>,
        events: mpsc::Receiver<AgentEvent>,
        approvals: mpsc::Receiver<ApprovalRequest>,
        dir: tempfile::TempDir,
        _task: tokio::task::JoinHandle<Result<()>>,
    }

    fn turn_rig(steps: Vec<Step>, auto_approve: bool) -> TurnRig {
        turn_rig_with(steps, auto_approve, 256, |_| {})
    }

    fn turn_rig_with(
        steps: Vec<Step>,
        auto_approve: bool,
        event_capacity: usize,
        set_up: impl FnOnce(&mut Agent),
    ) -> TurnRig {
        let provider = StepProvider::new(steps);
        let (mut agent, cancel) = build_test_agent_with_cancel(
            Vec::new(),
            Agent::build_initial_history(&Persona::builtin_default()),
        );
        let (approval_tx, approvals) = mpsc::channel(8);
        agent.provider = Box::new(provider.clone());
        agent.approval_tx = Some(approval_tx);
        agent.auto_approve = Arc::new(AtomicBool::new(auto_approve));
        set_up(&mut agent);
        let slot = agent.hand_over.clone();
        let (input, in_rx) = mpsc::channel(8);
        let (ev_tx, events) = mpsc::channel(event_capacity);
        TurnRig {
            provider,
            cancel,
            slot,
            input,
            events,
            approvals,
            dir: tempfile::tempdir().unwrap(),
            _task: tokio::spawn(agent.run(in_rx, ev_tx)),
        }
    }

    impl TurnRig {
        async fn ask(&self, prompt: &str) {
            self.input
                .send(AgentInput::UserPrompt(prompt.into()))
                .await
                .unwrap();
        }

        /// The events up to and including the next `Done`.
        async fn turn(&mut self) -> Vec<AgentEvent> {
            let mut seen = Vec::new();
            loop {
                let ev =
                    tokio::time::timeout(std::time::Duration::from_secs(20), self.events.recv())
                        .await
                        .expect("the turn ends")
                        .expect("the agent runs");
                let done = matches!(ev, AgentEvent::Done);
                seen.push(ev);
                if done {
                    return seen;
                }
            }
        }

        /// Wait for an event that `f` accepts.
        async fn until(&mut self, f: impl Fn(&AgentEvent) -> bool) {
            tokio::time::timeout(std::time::Duration::from_secs(20), async {
                while !f(&self.events.recv().await.expect("the agent runs")) {}
            })
            .await
            .expect("the event arrives");
        }

        /// Ask for the hand-over of turn 1 to a sub-agent whose socket is
        /// served by the caller and whose process is a plain `sleep`.
        fn offer(&self, script: &str) -> (oneshot::Receiver<HandOverNews>, u32) {
            let pid = hand_over::testing::stray_process(script);
            let entry = hand_over::testing::entry(pid, &self.socket());
            let (news, rx) = oneshot::channel();
            self.slot.offer(HandOverRequest {
                turn: 1,
                child: hand_over::SpareAgent::new(entry),
                child_prompt: Some(Persona::builtin_default().to_system_prompt()),
                news,
            });
            (rx, pid)
        }

        fn socket(&self) -> PathBuf {
            self.dir.path().join("child.sock")
        }

        /// A sub-agent's socket that accepts whatever comes.
        async fn accepting_child(
            &self,
        ) -> (crate::ipc::server::IpcServer, mpsc::Receiver<IpcMessage>) {
            let mut server = crate::ipc::server::IpcServer::bind(self.socket())
                .await
                .unwrap();
            let rx = server.take_rx().unwrap();
            (server, rx)
        }

        /// One whose first message is read and then met with `answer`, or with
        /// a closed connection.
        fn odd_child(&self, answer: Option<&'static str>) {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let listener = tokio::net::UnixListener::bind(self.socket()).unwrap();
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                BufReader::new(read).lines().next_line().await.unwrap();
                if let Some(answer) = answer {
                    write.write_all(answer.as_bytes()).await.unwrap();
                }
            });
        }

        /// The history as the next request shows it.
        async fn next_request(&mut self) -> Vec<Message> {
            self.ask("next").await;
            self.turn().await;
            let messages = self.provider.calls().pop().unwrap();
            assert_valid_request(&messages);
            messages
        }
    }

    fn texts(messages: &[Message]) -> String {
        format!("{messages:?}")
    }

    fn dones(events: &[AgentEvent]) -> usize {
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::Done))
            .count()
    }

    async fn delivered(rx: &mut mpsc::Receiver<IpcMessage>) -> String {
        match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("the work arrives")
        {
            Some(IpcMessage::Prompt { text, .. }) => text,
            other => panic!("expected the work, got {other:?}"),
        }
    }

    async fn end(pid: u32) {
        let mut spare = hand_over::SpareAgent::new(hand_over::testing::entry(
            pid,
            std::path::Path::new("/nonexistent"),
        ));
        assert!(spare.end().await);
    }

    #[tokio::test]
    async fn turns_cancelled_before_they_begin_ask_nothing_and_later_ones_run() {
        let mut rig = turn_rig(
            vec![Step::Answer(vec![text("later"), ProviderEvent::Done])],
            true,
        );
        // Esc came while turns 1 and 2 were still on their way.
        rig.cancel.cancel_own(2);
        rig.ask("one").await;
        rig.ask("two").await;
        for _ in 0..2 {
            let events = rig.turn().await;
            assert!(matches!(events[0], AgentEvent::TurnStart));
            assert_eq!(dones(&events), 1);
            assert!(!events.iter().any(|e| matches!(e, AgentEvent::Text { .. })));
        }
        assert!(rig.provider.calls().is_empty(), "nothing was asked");
        // Only now: it would be asked about before the line above looks.
        rig.input
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: None,
                text: "from a peer".into(),
                reply_to: None,
            })
            .await
            .unwrap();
        let peer = rig.turn().await;
        assert!(peer
            .iter()
            .any(|e| matches!(e, AgentEvent::Text { delta } if delta == "later")));
        rig.next_request().await;
        assert_eq!(rig.provider.calls().len(), 2);
    }

    #[tokio::test]
    async fn a_cancel_does_not_wait_for_the_response_headers() {
        let mut rig = turn_rig(vec![Step::Silent], true);
        rig.ask("one").await;
        rig.provider.called.notified().await;
        rig.cancel.cancel_own(1);
        assert_eq!(dones(&rig.turn().await), 1);
        rig.next_request().await;
    }

    /// The two waits on the model: before the first byte, and mid-answer.
    #[tokio::test]
    async fn a_turn_moves_while_the_model_is_answering() {
        for step in [Step::Silent, Step::Unfinished(vec![text("half an ans")])] {
            let streaming = matches!(step, Step::Unfinished(_));
            let mut rig = turn_rig(vec![step], true);
            let (_server, mut work) = rig.accepting_child().await;
            rig.ask("count the files").await;
            rig.provider.called.notified().await;
            if streaming {
                rig.until(|e| matches!(e, AgentEvent::Text { .. })).await;
            }
            let (news, pid) = rig.offer("exec sleep 60");
            let events = rig.turn().await;
            assert_eq!(dones(&events), 1);
            // The half answer's line is closed before anything else is said.
            assert_eq!(
                matches!(&events[0], AgentEvent::Text { delta } if delta == "\n"),
                streaming
            );
            assert!(events.iter().any(|e| matches!(
                e,
                AgentEvent::Info { message }
                    if message.contains("moved to the sub-agent bg-test")
                        && message.contains("without asking")
                        && message.contains("deny rules still apply")
            )));
            assert!(matches!(news.await, Ok(HandOverNews::Moved { .. })));

            let prompt = delivered(&mut work).await;
            assert!(prompt.contains("<current_request>\ncount the files"));
            assert!(prompt.contains("delivery=\"report\""));
            assert!(!prompt.contains("half an ans"));
            assert!(!prompt.contains("# Role"), "same persona");

            let next = texts(&rig.next_request().await);
            assert!(next.contains("moved to the sub-agent bg-test"), "{next}");
            assert!(!next.contains("half an ans"));
            end(pid).await;
        }
    }

    #[tokio::test]
    async fn a_running_tool_finishes_first_and_the_rest_of_the_batch_is_not_run() {
        let mark = tempfile::tempdir().unwrap();
        let (first, second) = (mark.path().join("first"), mark.path().join("second"));
        let mut rig = turn_rig(
            vec![Step::Answer(vec![
                bash(
                    "c1",
                    &format!("sleep 1; touch {}; echo FIRST-OUT", first.display()),
                ),
                bash("c2", &format!("touch {}", second.display())),
                ProviderEvent::Done,
            ])],
            true,
        );
        let (_server, mut work) = rig.accepting_child().await;
        rig.ask("build").await;
        rig.until(|e| matches!(e, AgentEvent::ToolCall { .. }))
            .await;
        let (news, pid) = rig.offer("exec sleep 60");
        rig.turn().await;
        assert!(matches!(news.await, Ok(HandOverNews::Moved { .. })));
        assert!(first.exists() && !second.exists());

        let prompt = delivered(&mut work).await;
        for expected in [
            "FIRST-OUT",
            "- finished: bash (id c1)",
            "- not run: bash (id c2)",
        ] {
            assert!(prompt.contains(expected), "{expected}: {prompt}");
        }
        let next = texts(&rig.next_request().await);
        assert!(next.contains("not run here"), "{next}");
        end(pid).await;
    }

    #[tokio::test]
    async fn an_open_approval_closes_and_its_call_goes_along() {
        let mut rig = turn_rig(
            vec![Step::Answer(vec![
                bash("c1", "echo no"),
                ProviderEvent::Done,
            ])],
            false,
        );
        let (_server, mut work) = rig.accepting_child().await;
        rig.ask("build").await;
        let question = rig.approvals.recv().await.unwrap();
        let (news, pid) = rig.offer("exec sleep 60");
        let events = rig.turn().await;
        assert!(question.response.is_closed());
        assert!(!events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolResult { .. })));
        assert!(matches!(news.await, Ok(HandOverNews::Moved { .. })));
        assert!(delivered(&mut work)
            .await
            .contains("- not run: bash (id c1)"));
        rig.next_request().await;
        end(pid).await;
    }

    #[tokio::test]
    async fn a_refused_hand_over_leaves_the_turn_here() {
        let mut rig = turn_rig(
            vec![
                Step::Answer(vec![bash("c1", "echo RAN-HERE"), ProviderEvent::Done]),
                Step::Answer(vec![text("finished"), ProviderEvent::Done]),
            ],
            false,
        );
        rig.odd_child(Some(
            "{\"kind\":\"error\",\"message\":\"agent is stopping\"}\n",
        ));
        rig.ask("build").await;
        let question = rig.approvals.recv().await.unwrap();
        let (news, pid) = rig.offer("exec sleep 60");
        // The question comes back, and its answer counts.
        let again = rig.approvals.recv().await.unwrap();
        assert!(question.response.is_closed());
        again.response.send(Verdict::Yes).unwrap();
        let events = rig.turn().await;
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::Info { message }
                if message.contains("agent is stopping") && message.contains("goes on here")
        )));
        assert!(events.iter().any(
            |e| matches!(e, AgentEvent::ToolResult { output, .. } if output.contains("RAN-HERE"))
        ));
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::Text { delta } if delta == "finished")));
        assert_eq!(dones(&events), 1);
        // The loop gets the unused sub-agent back.
        let Ok(HandOverNews::Unused { mut child, .. }) = news.await else {
            panic!("the sub-agent is unused");
        };
        assert_eq!(child.entry().pid, pid);
        assert!(child.end().await);
        assert!(!texts(&rig.next_request().await).contains("moved to"));
    }

    #[tokio::test]
    async fn without_a_clear_answer_the_sub_agent_is_gone_before_the_turn_goes_on() {
        let mut rig = turn_rig(
            vec![
                Step::Unfinished(vec![text("half")]),
                Step::Answer(vec![text("whole"), ProviderEvent::Done]),
            ],
            true,
        );
        rig.odd_child(None);
        rig.ask("build").await;
        rig.until(|e| matches!(e, AgentEvent::Text { .. })).await;
        let (news, pid) = rig.offer("exec sleep 60");
        rig.until(|e| matches!(e, AgentEvent::Info { message } if message.contains("has ended")))
            .await;
        assert!(!crate::ipc::registry::pid_alive(pid));
        let events = rig.turn().await;
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::Text { delta } if delta == "whole")));
        assert!(matches!(news.await, Ok(HandOverNews::Settled)));
        assert!(!texts(&rig.next_request().await).contains("moved to"));
    }

    #[tokio::test]
    async fn a_cancel_during_the_hand_over_gives_the_sub_agent_back() {
        let mut rig = turn_rig(vec![Step::Unfinished(vec![text("half")])], true);
        // A sub-agent that takes the connection and says nothing.
        let _listener = tokio::net::UnixListener::bind(rig.socket()).unwrap();
        rig.ask("build").await;
        rig.until(|e| matches!(e, AgentEvent::Text { .. })).await;
        let (news, _pid) = rig.offer("exec sleep 60");
        while rig.slot.withdraw().map(|r| rig.slot.offer(r)).is_some() {
            tokio::task::yield_now().await;
        }
        rig.cancel.cancel_own(1);
        assert_eq!(dones(&rig.turn().await), 1);
        let Ok(HandOverNews::Unused { mut child, .. }) = news.await else {
            panic!("the sub-agent is unused");
        };
        assert!(child.end().await);
        assert!(!texts(&rig.next_request().await).contains("moved to"));
    }

    #[tokio::test]
    async fn a_request_for_another_turn_is_left_alone() {
        let mut rig = turn_rig(Vec::new(), true);
        rig.ask("one").await;
        rig.turn().await;
        let (_news, pid) = rig.offer("exec sleep 60");
        // Turn 2 and a peer's turn both pass it by.
        rig.next_request().await;
        rig.input
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: None,
                text: "hi".into(),
                reply_to: None,
            })
            .await
            .unwrap();
        rig.turn().await;
        assert!(rig.slot.withdraw().is_some());
        end(pid).await;
    }

    // --- Calls of a backend that runs its own agent loop ---

    /// A rig whose first turn is played by the test through the sender.
    async fn hosted_rig(
        auto_approve: bool,
        set_up: impl FnOnce(&mut Agent),
    ) -> (TurnRig, mpsc::UnboundedSender<ProviderEvent>) {
        let (backend, events) = mpsc::unbounded_channel();
        let rig = turn_rig_with(vec![Step::Live(events)], auto_approve, 256, set_up);
        rig.ask("go").await;
        (rig, backend)
    }

    fn host(
        backend: &mpsc::UnboundedSender<ProviderEvent>,
        name: &str,
        args: Value,
    ) -> oneshot::Receiver<HostedResult> {
        let (reply, answer) = oneshot::channel();
        backend
            .send(ProviderEvent::HostedCall {
                name: name.into(),
                args,
                reply,
            })
            .unwrap();
        answer
    }

    fn host_bash(
        backend: &mpsc::UnboundedSender<ProviderEvent>,
        command: &str,
    ) -> oneshot::Receiver<HostedResult> {
        host(backend, "bash", serde_json::json!({ "command": command }))
    }

    async fn within<T>(what: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(20), what)
            .await
            .expect("it happens in time")
    }

    /// What `bash` printed, or the text of a result that is not its own.
    fn printed(output: &str) -> String {
        match serde_json::from_str::<Value>(output) {
            Ok(out) => out["stdout"].as_str().unwrap().trim_end().to_string(),
            Err(_) => output.to_string(),
        }
    }

    fn is_call(e: &AgentEvent) -> bool {
        matches!(e, AgentEvent::ToolCall { .. })
    }

    fn outputs(events: &[AgentEvent]) -> Vec<(bool, String)> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ToolResult { ok, output, .. } => Some((*ok, printed(output))),
                _ => None,
            })
            .collect()
    }

    /// The turn's part of a valid history, one line per message.
    fn outline(messages: &[Message]) -> Vec<String> {
        assert_valid_request(messages);
        messages
            .iter()
            .filter_map(|m| match m {
                Message::System { .. } => None,
                Message::User { content } => Some(format!("user {content}")),
                Message::Assistant {
                    content,
                    tool_calls,
                    ..
                } => {
                    assert!(tool_calls.iter().all(|c| c.arguments.is_object()));
                    let names: Vec<_> = tool_calls.iter().map(|c| c.name.as_str()).collect();
                    Some(format!("assistant {content}[{}]", names.join(",")))
                }
                Message::ToolResult {
                    content, is_error, ..
                } => Some(format!(
                    "{} {}",
                    if *is_error { "error" } else { "ok" },
                    printed(content)
                )),
            })
            .collect()
    }

    #[tokio::test]
    async fn a_hosted_call_runs_inside_the_answer() {
        let (mut rig, backend) = hosted_rig(true, |_| {}).await;
        backend.send(text("before")).unwrap();
        let answer = within(host_bash(&backend, "echo hi")).await.unwrap();
        assert_eq!(
            (printed(&answer.content).as_str(), answer.is_error),
            ("hi", false)
        );
        backend.send(text("after")).unwrap();
        backend.send(ProviderEvent::Done).unwrap();
        let events = rig.turn().await;
        let order: Vec<_> = events
            .iter()
            .map(|e| match e {
                AgentEvent::TurnStart => "start",
                AgentEvent::Text { delta } => delta.as_str(),
                AgentEvent::ToolCall { .. } => "call",
                AgentEvent::ToolResult { ok: true, .. } => "result",
                AgentEvent::Done => "done",
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(
            order,
            ["start", "before", "call", "result", "after", "done"]
        );
        let next = rig.next_request().await;
        assert_eq!(
            outline(&next),
            [
                "user go",
                "assistant before[bash]",
                "ok hi",
                "assistant after[]",
                "user next"
            ]
        );
        assert_eq!(rig.provider.calls().len(), 2, "one request per turn");
    }

    /// Neither a rule nor a missing tool ends the turn: the model is told.
    #[tokio::test]
    async fn a_hosted_call_meets_the_rules_and_the_tools_of_this_agent() {
        let (mut rig, backend) = hosted_rig(true, |agent| {
            agent.permissions = Arc::new(crate::permissions::Ruleset::from_config(
                &crate::config::PermissionsConfig {
                    deny: vec!["bash(rm:*)".into()],
                    allow: Vec::new(),
                    default_mode: None,
                },
            ));
            let denied = ["write".to_string()];
            agent.tools = ToolRegistry::build(&agent.config, None, Some(&denied));
        })
        .await;
        let denied = within(host_bash(&backend, "rm -rf /nonexistent"))
            .await
            .unwrap();
        let persona = within(host(
            &backend,
            "write",
            serde_json::json!({ "path": "/nonexistent/x", "content": "" }),
        ))
        .await
        .unwrap();
        let unknown = within(host(&backend, "no_such_tool", Value::Null))
            .await
            .unwrap();
        for (answer, why) in [
            (denied, "denied by permission rule: bash(rm:*)"),
            (persona, "tool not found: write"),
            (unknown, "tool not found: no_such_tool"),
        ] {
            assert_eq!((answer.content.as_str(), answer.is_error), (why, true));
        }
        assert!(rig.approvals.try_recv().is_err());
        backend.send(ProviderEvent::Done).unwrap();
        assert_eq!(outputs(&rig.turn().await).len(), 3);
        let next = rig.next_request().await;
        assert_eq!(outline(&next).len(), 1 + 3 * 2 + 1);
    }

    #[tokio::test]
    async fn a_hosted_call_asks_and_text_goes_on_meanwhile() {
        for (verdict, expected) in [
            (Verdict::Yes, ("ran", false)),
            (Verdict::No, ("user denied tool execution", true)),
        ] {
            let (mut rig, backend) = hosted_rig(false, |_| {}).await;
            let answer = host_bash(&backend, "echo ran");
            let question = within(rig.approvals.recv()).await.unwrap();
            assert_eq!(question.tool_name, "bash");
            backend.send(text("meanwhile")).unwrap();
            rig.until(|e| matches!(e, AgentEvent::Text { delta } if delta == "meanwhile"))
                .await;
            question.response.send(verdict).unwrap();
            let answer = within(answer).await.unwrap();
            assert_eq!(
                (printed(&answer.content).as_str(), answer.is_error),
                expected
            );
            backend.send(ProviderEvent::Done).unwrap();
            assert_eq!(
                outputs(&rig.turn().await),
                [(!expected.1, expected.0.to_string())]
            );
            let next = outline(&rig.next_request().await);
            assert_eq!(next[1], "assistant [bash]");
            assert_eq!(next[3], "assistant meanwhile[]");
        }
    }

    /// In a sub-agent the main agent decides about these calls too.
    #[tokio::test]
    async fn a_hosted_call_of_a_sub_agent_asks_despite_auto_approval() {
        let (to_main, _main) = mpsc::unbounded_channel();
        let (mut rig, backend) = hosted_rig(true, |agent| agent.to_main = Some(to_main)).await;
        let answer = host_bash(&backend, "echo ran");
        let question = within(rig.approvals.recv()).await.unwrap();
        question.response.send(Verdict::No).unwrap();
        assert!(within(answer).await.unwrap().is_error);
    }

    #[tokio::test]
    async fn a_cancel_closes_the_question_of_a_hosted_call() {
        let (mut rig, backend) = hosted_rig(false, |_| {}).await;
        backend.send(text("before")).unwrap();
        let first = host_bash(&backend, "echo one");
        let second = host_bash(&backend, "echo two");
        let question = within(rig.approvals.recv()).await.unwrap();
        // Read by the loop before the cancel comes.
        backend.send(text("tail")).unwrap();
        rig.until(|e| matches!(e, AgentEvent::Text { delta } if delta == "tail"))
            .await;
        rig.cancel.cancel_own(1);
        let events = rig.turn().await;
        assert_eq!(dones(&events), 1);
        assert_eq!(
            outputs(&events),
            [(false, "user denied tool execution".to_string())]
        );
        assert!(question.response.is_closed());
        assert!(within(first).await.is_err() && within(second).await.is_err());
        assert!(rig.approvals.try_recv().is_err(), "the second never asks");
        assert_eq!(
            outline(&rig.next_request().await),
            [
                "user go",
                "assistant before[bash]",
                "error user denied tool execution",
                "assistant [bash]",
                "error cancelled by user",
                "assistant tail[]",
                "user next"
            ]
        );
    }

    #[tokio::test]
    async fn a_cancel_abandons_the_tool_of_a_hosted_call() {
        let (mut rig, backend) = hosted_rig(true, |_| {}).await;
        let answer = host_bash(&backend, "sleep 60");
        rig.until(is_call).await;
        rig.cancel.cancel_own(1);
        let events = rig.turn().await;
        assert_eq!(dones(&events), 1);
        assert_eq!(outputs(&events), [(false, "cancelled by user".to_string())]);
        assert!(within(answer).await.is_err());
        assert_eq!(
            outline(&rig.next_request().await)[1..3],
            ["assistant [bash]", "error cancelled by user"]
        );
    }

    /// They run in order of arrival, the text stays with the call it came
    /// before, and `max_tool_iterations` does not count them.
    #[tokio::test]
    async fn two_hosted_calls_run_one_after_the_other() {
        let (mut rig, backend) = hosted_rig(true, |agent| {
            agent.config.runtime.max_tool_iterations = 1;
        })
        .await;
        let gate = rig.dir.path().join("gate");
        let first = host_bash(
            &backend,
            &format!(
                "while [ ! -e {} ]; do sleep 0.05; done; echo one",
                gate.display()
            ),
        );
        rig.until(is_call).await;
        backend.send(text("between")).unwrap();
        let mut second = host_bash(&backend, "echo two");
        backend.send(text("tail")).unwrap();
        // Everything is read and shown while the first one runs.
        rig.until(|e| matches!(e, AgentEvent::Text { delta } if delta == "between"))
            .await;
        rig.until(|e| matches!(e, AgentEvent::Text { delta } if delta == "tail"))
            .await;
        assert!(second.try_recv().is_err());
        assert!(rig.events.try_recv().is_err(), "the second one waits");
        std::fs::write(&gate, "").unwrap();
        assert_eq!(printed(&within(first).await.unwrap().content), "one");
        assert_eq!(printed(&within(second).await.unwrap().content), "two");
        backend.send(ProviderEvent::Done).unwrap();
        let events = rig.turn().await;
        assert_eq!(
            outputs(&events),
            [(true, "one".to_string()), (true, "two".to_string())]
        );
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::Info { .. })));
        assert_eq!(
            outline(&rig.next_request().await),
            [
                "user go",
                "assistant [bash]",
                "ok one",
                "assistant between[bash]",
                "ok two",
                "assistant tail[]",
                "user next"
            ]
        );
    }

    /// The backend drops its receivers: of a call that is being asked about, of
    /// one that runs, and of one that waits. The turn goes on.
    #[tokio::test]
    async fn a_withdrawn_hosted_call_is_given_up() {
        for auto_approve in [false, true] {
            let (mut rig, backend) = hosted_rig(auto_approve, |_| {}).await;
            let open = host_bash(&backend, "sleep 60");
            let waiting = host_bash(&backend, "echo never");
            rig.until(is_call).await;
            let question = if auto_approve {
                None
            } else {
                Some(within(rig.approvals.recv()).await.unwrap())
            };
            drop(waiting);
            drop(open);
            rig.until(|e| {
                matches!(e, AgentEvent::ToolResult { ok: false, output, .. }
                    if output == WITHDRAWN_TOOL_OUTPUT)
            })
            .await;
            assert!(question.is_none_or(|q| q.response.is_closed()));
            backend.send(text("goes on")).unwrap();
            backend.send(ProviderEvent::Done).unwrap();
            let events = rig.turn().await;
            assert!(!events.iter().any(is_call), "the waiting one never starts");
            assert_eq!(
                outline(&rig.next_request().await)[1..6],
                [
                    "assistant [bash]".to_string(),
                    format!("error {WITHDRAWN_TOOL_OUTPUT}"),
                    "assistant [bash]".to_string(),
                    format!("error {NOT_STARTED_TOOL_OUTPUT}"),
                    "assistant goes on[]".to_string(),
                ]
            );
        }
    }

    /// The backend's program ends while one call runs and another waits.
    #[tokio::test]
    async fn a_turn_that_ends_gives_up_its_hosted_calls() {
        for failure in [true, false] {
            let (mut rig, backend) = hosted_rig(true, |_| {}).await;
            let open = host_bash(&backend, "sleep 60");
            let waiting = host_bash(&backend, "echo never");
            rig.until(is_call).await;
            if failure {
                backend
                    .send(ProviderEvent::Error {
                        message: "the program ended".into(),
                    })
                    .unwrap();
            }
            drop(backend);
            let events = rig.turn().await;
            assert_eq!(dones(&events), 1);
            assert_eq!(
                events.iter().any(|e| matches!(e, AgentEvent::Error { .. })),
                failure
            );
            assert_eq!(
                outputs(&events),
                [(false, WITHDRAWN_TOOL_OUTPUT.to_string())]
            );
            assert!(within(open).await.is_err() && within(waiting).await.is_err());
            assert_eq!(outline(&rig.next_request().await).len(), 6);
        }
    }

    /// The program behind the backend dies during a call: the backend drops the
    /// receiver and reports the error, so the call's last line and the turn's go
    /// to the log at the same moment.
    #[tokio::test]
    async fn a_call_given_up_does_not_block_the_log() {
        let logs = tempfile::tempdir().unwrap();
        for auto_approve in [true, false] {
            let id = AgentId::new();
            let log = ConversationLog::open(logs.path(), &id).await.unwrap();
            let (mut rig, backend) = hosted_rig(auto_approve, |agent| agent.log = Some(log)).await;
            let answer = host_bash(&backend, "sleep 60");
            rig.until(is_call).await;
            if !auto_approve {
                within(rig.approvals.recv()).await.unwrap();
            }
            // Until the call's own line is written.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            // No await in between: the loop meets all of it at once.
            drop(answer);
            for delta in ["a", "b"] {
                backend
                    .send(ProviderEvent::Thinking { text: delta.into() })
                    .unwrap();
            }
            backend
                .send(ProviderEvent::Error {
                    message: "the program ended".into(),
                })
                .unwrap();
            backend.send(ProviderEvent::Done).unwrap();
            let events = rig.turn().await;
            assert_eq!(dones(&events), 1);
            assert_eq!(outputs(&events).len(), 1);
            rig.next_request().await;
        }
    }

    /// The same for the event channel: whoever waits in its line first gets the
    /// next free place, and has to be there to take it.
    #[tokio::test]
    async fn a_full_event_channel_does_not_block_a_hosted_call() {
        let (backend, events) = mpsc::unbounded_channel();
        let mut rig = turn_rig_with(vec![Step::Live(events)], true, 1, |_| {});
        rig.ask("go").await;
        let calls: Vec<_> = (0..20)
            .map(|i| {
                let answer = host_bash(&backend, &format!("echo {i}"));
                for _ in 0..20 {
                    backend.send(text("x")).unwrap();
                }
                answer
            })
            .collect();
        let answers = async {
            for (i, call) in calls.into_iter().enumerate() {
                // Texts come in while the results do.
                for _ in 0..20 {
                    backend.send(text("y")).unwrap();
                }
                assert_eq!(printed(&call.await.unwrap().content), i.to_string());
            }
            backend.send(ProviderEvent::Done).unwrap();
        };
        let (_, events) = within(async { tokio::join!(answers, rig.turn()) }).await;
        assert_eq!(outputs(&events).len(), 20);
    }

    #[tokio::test]
    async fn compaction_runs_no_hosted_call() {
        let (reply, answer) = oneshot::channel();
        let mut history = Agent::build_initial_history(&Persona::builtin_default());
        for i in 0..20 {
            history.push(Message::User {
                content: format!("question {i} {}", "x".repeat(2000)),
            });
        }
        let mut agent = build_test_agent(
            vec![vec![
                ProviderEvent::HostedCall {
                    name: "bash".into(),
                    args: serde_json::json!({ "command": "echo hi" }),
                    reply,
                },
                text("a summary"),
                ProviderEvent::Done,
            ]],
            history,
        );
        agent.config.history.enabled = true;
        agent.config.history.max_context_tokens = 5000;
        let (ev_tx, mut ev_rx) = mpsc::channel(32);
        agent.maybe_compact_history(&ev_tx, 1).await;
        drop(ev_tx);
        while let Some(ev) = ev_rx.recv().await {
            assert!(matches!(ev, AgentEvent::Info { .. }), "{ev:?}");
        }
        assert!(answer.await.is_err());
        assert!(texts(&agent.history).contains("a summary"));
        assert_valid_request(&agent.history);
    }

    /// The quiet exit: a flagged agent whose input channel goes quiet after
    /// the last processed turn ends its loop by itself — the task finishes
    /// with `Ok(())`, which is what a headless owner's wait (or the serve
    /// loop's quiet-exit arm) needs. Fold-verified by the companion test
    /// below: without the flag the same input leaves the agent waiting.
    #[tokio::test]
    async fn exit_when_idle_ends_the_loop_once_the_work_is_done() {
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = Agent {
            exit_when_idle: true,
            ..build_test_agent(vec![vec![ProviderEvent::Done]], history.clone())
        };
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("parent".into()),
                text: "do the work".into(),
                reply_to: None,
            })
            .await
            .unwrap();
        // Drop the sender: with the turn done and the channel quiet, the
        // flagged loop has nothing left to wait for.
        drop(in_tx);

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("the flagged agent must finish on its own")
            .unwrap();
        assert!(outcome.is_ok());
        // The terminal event of the one turn was still delivered.
        let mut saw_done = false;
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, AgentEvent::Done) {
                saw_done = true;
            }
        }
        assert!(saw_done, "the last turn's Done must still be emitted");
    }

    /// The quiet exit must not fire early: with the flag on and **another
    /// input already queued**, the agent must not end its loop after the first
    /// turn — the queued prompt is still owed its turn. Both prompts are
    /// served (two `Done` events), and only then does the flagged agent end,
    /// although its sender stays alive (the serve shape).
    #[tokio::test]
    async fn a_queued_prompt_is_served_before_a_flagged_agent_ends() {
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = Agent {
            exit_when_idle: true,
            ..build_test_agent(
                vec![vec![ProviderEvent::Done], vec![ProviderEvent::Done]],
                history.clone(),
            )
        };
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        // Queue both prompts before the agent starts, so the second one is
        // waiting at the quiet-check that follows the first turn.
        for text in ["first", "second"] {
            in_tx
                .send(AgentInput::PeerPrompt {
                    from: AgentId::new(),
                    from_name: Some("parent".into()),
                    text: text.into(),
                    reply_to: None,
                })
                .await
                .unwrap();
        }
        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("the flagged agent must end once the queue is served")
            .unwrap();
        assert!(outcome.is_ok());
        let mut dones = 0;
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, AgentEvent::Done) {
                dones += 1;
            }
        }
        assert_eq!(
            dones, 2,
            "both queued prompts must be served before the end"
        );
        drop(in_tx); // alive until here: the end did not depend on it
    }

    /// Regression pin for the serve shape: the IPC forwarder keeps a sender
    /// alive for the whole session, so the input channel never closes. A
    /// flagged agent must still end on its own once its queue is empty after
    /// a turn, and it raises the session's `stopping` flag on the way out (the
    /// IPC server then refuses new prompts instead of acking them).
    #[tokio::test]
    async fn a_flagged_agent_ends_on_its_own_while_its_sender_stays_alive() {
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let stopping = Arc::new(AtomicBool::new(false));
        let agent = Agent {
            exit_when_idle: true,
            stopping: stopping.clone(),
            ..build_test_agent(vec![vec![ProviderEvent::Done]], history.clone())
        };
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("parent".into()),
                text: "do the work".into(),
                reply_to: None,
            })
            .await
            .unwrap();

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("a flagged agent must end although its sender is alive")
            .unwrap();
        assert!(outcome.is_ok());
        assert!(
            stopping.load(Ordering::SeqCst),
            "the quiet exit must shut the IPC front door"
        );
        let mut saw_done = false;
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, AgentEvent::Done) {
                saw_done = true;
            }
        }
        assert!(saw_done, "the turn's Done must still be emitted");
        drop(in_tx); // alive until here: the end did not depend on it
    }

    /// The race of the quiet exit: a prompt the IPC server accepted (and
    /// acked) just before the agent shut the door reaches the queue only
    /// after the agent found it empty. It arrives while `stopping` is already
    /// up — and must be **served**, not skipped as a shutdown would skip it,
    /// before the agent ends.
    #[tokio::test]
    async fn a_prompt_in_flight_at_the_quiet_check_is_served_before_the_end() {
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let stopping = Arc::new(AtomicBool::new(false));
        let agent = Agent {
            exit_when_idle: true,
            stopping: stopping.clone(),
            ..build_test_agent(
                vec![vec![ProviderEvent::Done], vec![ProviderEvent::Done]],
                history.clone(),
            )
        };
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("parent".into()),
                text: "first".into(),
                reply_to: None,
            })
            .await
            .unwrap();
        // The agent finds its queue empty and raises `stopping`.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !stopping.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the quiet exit must raise stopping");
        // Now the in-flight prompt lands, as the forwarder would push it.
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("parent".into()),
                text: "accepted before the door closed".into(),
                reply_to: None,
            })
            .await
            .expect("the agent must still be draining its queue");

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("the flagged agent must end after serving it")
            .unwrap();
        assert!(outcome.is_ok());
        let mut dones = 0;
        let mut skipped = false;
        while let Ok(ev) = ev_rx.try_recv() {
            match ev {
                AgentEvent::Done => dones += 1,
                AgentEvent::Info { message } if message.contains("skipped") => skipped = true,
                _ => {}
            }
        }
        assert!(!skipped, "an accepted prompt must not be skipped");
        assert_eq!(dones, 2, "the in-flight prompt must get its own turn");
        drop(in_tx);
    }

    /// Companion to the quiet-exit pin: without the flag a headless agent
    /// keeps waiting for the next input after its work, so the peer persists
    /// afterwards.
    #[tokio::test]
    async fn without_the_flag_the_agent_keeps_waiting_after_its_work() {
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = Agent {
            exit_when_idle: false,
            ..build_test_agent(vec![vec![ProviderEvent::Done]], history.clone())
        };
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("parent".into()),
                text: "do the work".into(),
                reply_to: None,
            })
            .await
            .unwrap();

        // Wait for the turn's Done, then prove the agent is still parked (a
        // second recv on the same handle resolves only if the loop ended —
        // race it with a short timeout and require the timeout).
        loop {
            match ev_rx.recv().await {
                Some(AgentEvent::Done) => break,
                Some(_) => continue,
                None => panic!("the unflagged agent must not end its loop"),
            }
        }
        let still_running = tokio::time::timeout(std::time::Duration::from_millis(300), async {
            let _ = handle.await;
        })
        .await
        .is_err();
        assert!(
            still_running,
            "without --exit-when-idle the agent must keep waiting"
        );
        drop(in_tx); // release the task for the test framework
    }

    #[tokio::test]
    async fn agent_emits_text_and_done() {
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = build_test_agent(
            vec![vec![
                ProviderEvent::Text {
                    delta: "hello ".into(),
                },
                ProviderEvent::Text {
                    delta: "world".into(),
                },
                ProviderEvent::Done,
            ]],
            history,
        );
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::UserPrompt("hi".into()))
            .await
            .unwrap();

        let mut text = String::new();
        let mut saw_done = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::Text { delta } => text.push_str(&delta),
                AgentEvent::Done => {
                    saw_done = true;
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(text, "hello world");
        assert!(saw_done);

        drop(in_tx);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn agent_completes_tool_use_cycle_with_shell() {
        // Turn 1: request a shell tool call
        // Turn 2: reflect tool result and finish with text
        let scripts = vec![
            vec![
                ProviderEvent::ToolUse {
                    id: "call-1".into(),
                    name: "bash".into(),
                    args: serde_json::json!({"command": "echo agent-cli-test"}),
                },
                ProviderEvent::Done,
            ],
            vec![
                ProviderEvent::Text {
                    delta: "tool ran".into(),
                },
                ProviderEvent::Done,
            ],
        ];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = build_test_agent(scripts, history);
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::UserPrompt("run echo".into()))
            .await
            .unwrap();

        let mut tool_called = false;
        let mut tool_ok = false;
        let mut text = String::new();
        let mut tool_output_contains_test = false;
        let mut saw_done = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::ToolCall { name, .. } if name == "bash" => {
                    tool_called = true;
                }
                AgentEvent::ToolResult { name, ok, output } if name == "bash" => {
                    tool_ok = ok;
                    tool_output_contains_test = output.contains("agent-cli-test");
                }
                AgentEvent::Text { delta } => text.push_str(&delta),
                AgentEvent::Done => {
                    saw_done = true;
                    break;
                }
                _ => {}
            }
        }

        assert!(tool_called, "tool call event missing");
        assert!(tool_ok, "tool result was not ok");
        assert!(tool_output_contains_test, "stdout did not include marker");
        assert_eq!(text, "tool ran");
        assert!(saw_done);

        drop(in_tx);
        let _ = handle.await;
    }

    /// Verify that when the tool_use loop reaches `max_tool_iterations`, `AgentEvent::Info {
    /// message: "max tool-use iterations reached" }` and `AgentEvent::Done` are emitted in that
    /// order, and `AgentEvent::Error` is not emitted. Default (24) is too slow, so override to
    /// `max_tool_iterations = 4` for this test.
    #[tokio::test]
    async fn agent_emits_max_tool_iterations_info_when_loop_caps() {
        // Prepare 5 scripts, but process_turn caps at 4 iterations (5th is never called).
        let mut scripts = Vec::new();
        for i in 0..5 {
            scripts.push(vec![
                ProviderEvent::ToolUse {
                    id: format!("call-{i}"),
                    name: "bash".into(),
                    args: serde_json::json!({"command": "echo loop"}),
                },
                ProviderEvent::Done,
            ]);
        }
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let mut agent = build_test_agent(scripts, history);
        agent.config.runtime.max_tool_iterations = 4;
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(64);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::UserPrompt("loop forever".into()))
            .await
            .unwrap();

        let mut tool_calls = 0usize;
        let mut tool_results = 0usize;
        let mut info_messages: Vec<String> = Vec::new();
        let mut error_count = 0usize;
        let mut saw_done = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::ToolCall { name, .. } if name == "bash" => tool_calls += 1,
                AgentEvent::ToolResult { name, .. } if name == "bash" => tool_results += 1,
                AgentEvent::Info { message } => info_messages.push(message),
                AgentEvent::Error { .. } => error_count += 1,
                AgentEvent::Done => {
                    saw_done = true;
                    break;
                }
                _ => {}
            }
        }

        assert_eq!(tool_calls, 4, "expected 4 tool calls (max_iterations cap)");
        assert_eq!(tool_results, 4, "expected 4 tool results");
        assert_eq!(
            error_count, 0,
            "no Error events should be emitted on loop cap"
        );
        assert!(
            info_messages
                .iter()
                .any(|m| m == "max tool-use iterations reached"),
            "Info {{ message: 'max tool-use iterations reached' }} not found, got: {info_messages:?}"
        );
        assert!(saw_done, "Done event missing");

        drop(in_tx);
        let _ = handle.await;
    }

    /// Iteration-cap boundary (lower limit): `max_tool_iterations = 0` is clamped to 1 iteration by
    /// `.max(1)`. With 1 iteration, emitting a tool_use means the loop cannot continue, so Info + Done fire
    /// immediately.
    #[tokio::test]
    async fn agent_clamps_zero_max_tool_iterations_to_one() {
        let scripts = vec![
            vec![
                ProviderEvent::ToolUse {
                    id: "call-0".into(),
                    name: "bash".into(),
                    args: serde_json::json!({"command": "echo clamped"}),
                },
                ProviderEvent::Done,
            ],
            // Second script onward is never called (capped at 1 iteration).
            vec![ProviderEvent::Done],
        ];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let mut agent = build_test_agent(scripts, history);
        agent.config.runtime.max_tool_iterations = 0; // clamped to 1 via .max(1)
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::UserPrompt("test clamp".into()))
            .await
            .unwrap();

        let mut tool_calls = 0usize;
        let mut info_messages: Vec<String> = Vec::new();
        let mut saw_done = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::ToolCall { .. } => tool_calls += 1,
                AgentEvent::Info { message } => info_messages.push(message),
                AgentEvent::Done => {
                    saw_done = true;
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(tool_calls, 1, "0 should be clamped to 1 iteration");
        assert!(
            info_messages
                .iter()
                .any(|m| m == "max tool-use iterations reached"),
            "Info should fire because 1 iteration with tool_use cannot continue"
        );
        assert!(saw_done);

        drop(in_tx);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn agent_set_system_prompt_replaces_first_message() {
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = build_test_agent(vec![vec![ProviderEvent::Done]], history);
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::SetSystemPrompt("NEW SYSTEM".into()))
            .await
            .unwrap();

        // Receive one Info notification and finish
        let mut got_info = false;
        if let Some(AgentEvent::Info { message }) = ev_rx.recv().await {
            got_info = message.contains("system prompt");
        }
        assert!(got_info);

        drop(in_tx);
        let _ = handle.await;
    }

    /// `Context` — the result of a `!` command — appends exactly one message
    /// and does nothing else: no provider request, no event, no turn. The
    /// append is verified indirectly through `ClearHistory`'s removal count,
    /// which is also the proof that no event was emitted in between.
    #[tokio::test]
    async fn context_appends_one_message_without_running_a_turn() {
        // One script, which must still be unconsumed after the Context input:
        // if a turn had run, the following prompt would find nothing to reply.
        let scripts = vec![vec![
            ProviderEvent::Text {
                delta: "answer".into(),
            },
            ProviderEvent::Done,
        ]];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = build_test_agent(scripts, history);
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);
        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });

        in_tx
            .send(AgentInput::Context {
                text: "I ran a shell command in my terminal.\n\n$ echo hi".into(),
                source: ContextSource::Shell {
                    command: "echo hi".into(),
                    status: "exit status: 0".into(),
                },
            })
            .await
            .unwrap();

        // The very next event must be the one `ClearHistory` produces: the
        // context input emitted none of its own.
        in_tx.send(AgentInput::ClearHistory).await.unwrap();
        match ev_rx.recv().await.expect("info expected") {
            AgentEvent::Info { message } => {
                assert!(message.contains("history cleared"), "{message}");
                assert!(
                    message.contains("1 message(s) removed"),
                    "the context added exactly one message: {message}"
                );
            }
            other => panic!("context must not emit an event of its own: {other:?}"),
        }

        // And the conversation still works: the unconsumed script answers now.
        in_tx
            .send(AgentInput::UserPrompt("and now?".into()))
            .await
            .unwrap();
        let mut saw_text = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::Text { delta } if delta == "answer" => saw_text = true,
                AgentEvent::Done => break,
                _ => {}
            }
        }
        assert!(saw_text, "the provider script was still unconsumed");

        drop(in_tx);
        let _ = handle.await;
    }

    /// `ClearHistory` issued from `/clear` resets history to the persona-derived System message only.
    #[tokio::test]
    async fn clear_history_resets_to_system_only() {
        // Prepare 1 script that returns text on turn 1 (next turn is not consumed)
        let scripts = vec![vec![
            ProviderEvent::Text { delta: "hi".into() },
            ProviderEvent::Done,
        ]];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = build_test_agent(scripts, history);
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        // There is no way to inspect Agent's internal history after process_turn,
        // so we indirectly verify via the Info message count difference
        // ("0 message(s) removed" vs "2 message(s) removed").
        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });

        // Turn 1: consume UserPrompt -> Assistant text -> Done
        in_tx
            .send(AgentInput::UserPrompt("first".into()))
            .await
            .unwrap();
        // Consume text and Done
        let mut saw_done = false;
        while let Some(ev) = ev_rx.recv().await {
            if matches!(ev, AgentEvent::Done) {
                saw_done = true;
                break;
            }
        }
        assert!(saw_done);

        // At this point history = [System, User("first"), Assistant("hi")] (2 non-System out of 3).
        in_tx.send(AgentInput::ClearHistory).await.unwrap();
        let info = ev_rx.recv().await.expect("info expected");
        match info {
            AgentEvent::Info { message } => {
                assert!(
                    message.contains("history cleared"),
                    "unexpected info: {message}"
                );
                assert!(
                    message.contains("2 message(s) removed"),
                    "expected 2 messages removed, got: {message}"
                );
            }
            other => panic!("expected Info, got {:?}", other),
        }

        drop(in_tx);
        let _ = handle.await;
    }

    /// After `ClearHistory`, history contains only the System message and the persona lineage is preserved.
    /// (Ensures the next turn starts from the same state as the very first turn.)
    #[tokio::test]
    async fn clear_history_then_next_prompt_starts_fresh() {
        let scripts = vec![
            vec![
                ProviderEvent::Text {
                    delta: "first-reply".into(),
                },
                ProviderEvent::Done,
            ],
            vec![
                ProviderEvent::Text {
                    delta: "second-reply".into(),
                },
                ProviderEvent::Done,
            ],
        ];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = build_test_agent(scripts, history);
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });

        // Turn 1 -> Done
        in_tx
            .send(AgentInput::UserPrompt("first".into()))
            .await
            .unwrap();
        while let Some(ev) = ev_rx.recv().await {
            if matches!(ev, AgentEvent::Done) {
                break;
            }
        }

        // Clear history -> consume and discard Info
        in_tx.send(AgentInput::ClearHistory).await.unwrap();
        let _ = ev_rx.recv().await;

        // Turn 2 also fires text -> Done as prepared in the script
        in_tx
            .send(AgentInput::UserPrompt("second".into()))
            .await
            .unwrap();
        let mut text = String::new();
        let mut saw_done = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::Text { delta } => text.push_str(&delta),
                AgentEvent::Done => {
                    saw_done = true;
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(text, "second-reply");
        assert!(saw_done);

        drop(in_tx);
        let _ = handle.await;
    }

    /// `ClearHistory` also reaches the provider, once and before the next
    /// request; nothing else resets its conversation.
    #[tokio::test]
    async fn clear_history_resets_the_provider_conversation() {
        let mut rig = turn_rig(Vec::new(), true);
        rig.ask("one").await;
        rig.turn().await;
        assert!(rig.provider.resets.lock().unwrap().is_empty());
        rig.input.send(AgentInput::ClearHistory).await.unwrap();
        rig.ask("two").await;
        rig.turn().await;
        assert_eq!(*rig.provider.resets.lock().unwrap(), [1]);
        assert_eq!(rig.provider.calls().len(), 2);
    }

    /// When approval `true` is returned via approval_tx, the tool is executed and its result is reflected.
    #[tokio::test]
    async fn approval_channel_grants_tool_execution() {
        let scripts = vec![
            vec![
                ProviderEvent::ToolUse {
                    id: "call-1".into(),
                    name: "bash".into(),
                    args: serde_json::json!({"command": "echo approved"}),
                },
                ProviderEvent::Done,
            ],
            vec![
                ProviderEvent::Text {
                    delta: "after-tool".into(),
                },
                ProviderEvent::Done,
            ],
        ];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let mut agent = build_test_agent(scripts, history);
        // Disable auto_approve to require the approval channel
        agent.auto_approve = Arc::new(AtomicBool::new(false));
        let (approval_tx, mut approval_rx) = mpsc::channel::<ApprovalRequest>(4);
        agent.approval_tx = Some(approval_tx);

        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        // Stub handler that returns y (true) for approval requests
        tokio::spawn(async move {
            while let Some(req) = approval_rx.recv().await {
                let _ = req.response.send(Verdict::Yes);
            }
        });

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::UserPrompt("run echo".into()))
            .await
            .unwrap();

        let mut tool_ok = false;
        let mut output_contains_marker = false;
        let mut text = String::new();
        let mut saw_done = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::ToolResult { name, ok, output } if name == "bash" => {
                    tool_ok = ok;
                    output_contains_marker = output.contains("approved");
                }
                AgentEvent::Text { delta } => text.push_str(&delta),
                AgentEvent::Done => {
                    saw_done = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(tool_ok, "tool should be approved and succeed");
        assert!(
            output_contains_marker,
            "expected echo output to include marker"
        );
        assert_eq!(text, "after-tool");
        assert!(saw_done);

        drop(in_tx);
        let _ = handle.await;
    }

    /// When approval `false` is returned, the tool is not executed and "user denied tool execution" is returned.
    #[tokio::test]
    async fn approval_channel_denial_skips_tool() {
        let scripts = vec![
            vec![
                ProviderEvent::ToolUse {
                    id: "call-deny".into(),
                    name: "bash".into(),
                    args: serde_json::json!({"command": "echo denied"}),
                },
                ProviderEvent::Done,
            ],
            vec![
                ProviderEvent::Text { delta: "ok".into() },
                ProviderEvent::Done,
            ],
        ];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let mut agent = build_test_agent(scripts, history);
        agent.auto_approve = Arc::new(AtomicBool::new(false));
        let (approval_tx, mut approval_rx) = mpsc::channel::<ApprovalRequest>(4);
        agent.approval_tx = Some(approval_tx);

        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        tokio::spawn(async move {
            while let Some(req) = approval_rx.recv().await {
                let _ = req.response.send(Verdict::No);
            }
        });

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::UserPrompt("denied".into()))
            .await
            .unwrap();

        let mut tool_denied = false;
        let mut saw_done = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::ToolResult { name, ok, output } if name == "bash" => {
                    tool_denied = !ok && output.contains("denied tool execution");
                }
                AgentEvent::Done => {
                    saw_done = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(tool_denied, "tool result should reflect user denial");
        assert!(saw_done);

        drop(in_tx);
        let _ = handle.await;
    }

    /// An approval request nobody answers must not park the turn forever.
    /// The agent's input is strictly serial: a wedged turn here would leave
    /// every later input — a peer prompt's turn, specifically — unprocessed
    /// for as long as the wait lasted. A raised cancellation denies the call,
    /// unwinds the turn through the normal cancelled path, and lets the queue
    /// advance to the prompt that was waiting behind it.
    #[tokio::test]
    async fn cancellation_frees_an_unanswered_approval() {
        let scripts = vec![
            vec![
                ProviderEvent::ToolUse {
                    id: "call-stuck".into(),
                    name: "bash".into(),
                    args: serde_json::json!({"command": "echo blocked"}),
                },
                ProviderEvent::Done,
            ],
            // The queued peer prompt's turn: it must RUN once the unwind has
            // landed (a user cancel stops one turn, not the session).
            vec![
                ProviderEvent::Text {
                    delta: "queued prompt answered".into(),
                },
                ProviderEvent::Done,
            ],
        ];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let (mut agent, cancel) = build_test_agent_with_cancel(scripts, history);
        agent.auto_approve = Arc::new(AtomicBool::new(false));
        // Approval wire present, but NOTHING ever answers it — the unattended
        // session shape.
        let (approval_tx, approval_rx) = mpsc::channel::<ApprovalRequest>(4);
        agent.approval_tx = Some(approval_tx);
        std::mem::forget(approval_rx);

        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);
        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });

        in_tx
            .send(AgentInput::UserPrompt("stuck on approval".into()))
            .await
            .unwrap();
        // The second input queues behind the first, i.e. behind the
        // unanswered approval, until the cancellation frees the turn.
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: None,
                text: "queued behind the wedge".into(),
                reply_to: None,
            })
            .await
            .unwrap();

        // Wait until the turn is visibly parked on the approval (the tool
        // call announced, no result yet), then cancel it.
        let mut saw_tool_call = false;
        let mut saw_denial = false;
        let mut saw_queued_turn_process = false;
        let mut saw_cancelled_turn = false;
        let mut saw_second_done = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::ToolCall { .. } => {
                    saw_tool_call = true;
                    cancel.cancel();
                }
                AgentEvent::ToolResult { ok, output, .. } => {
                    saw_denial |= !ok && output.contains("user denied tool execution");
                }
                AgentEvent::Info { message } => {
                    if message.contains("peer prompt received from") {
                        saw_queued_turn_process = true;
                    }
                }
                AgentEvent::Done => {
                    saw_cancelled_turn = true;
                    if saw_queued_turn_process {
                        saw_second_done = true;
                        break;
                    }
                    // Do not break: the queued peer prompt is dequeued AFTER
                    // this terminal event, so keep collecting until it is
                    // visibly processed.
                }
                _ => {}
            }
            if saw_second_done {
                break;
            }
        }
        assert!(saw_tool_call, "the turn should reach the approval gate");
        assert!(
            saw_denial,
            "the cancelled approval should be denied, not hung on"
        );
        assert!(
            saw_queued_turn_process,
            "the prompt queued behind the wedge should RUN after the unwind — \
             a user cancel stops the turn, not the session"
        );
        assert!(saw_second_done, "the queued prompt's turn should complete");
        assert!(
            saw_cancelled_turn,
            "the first turn should close as cancelled"
        );

        drop(in_tx);
        let _ = handle.await;
    }

    /// When `auto_approve = true`, execution proceeds immediately without going through approval_tx.
    #[tokio::test]
    async fn auto_approve_atomic_skips_approval_channel() {
        let scripts = vec![
            vec![
                ProviderEvent::ToolUse {
                    id: "call-auto".into(),
                    name: "bash".into(),
                    args: serde_json::json!({"command": "echo auto"}),
                },
                ProviderEvent::Done,
            ],
            vec![ProviderEvent::Done],
        ];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let mut agent = build_test_agent(scripts, history);
        // auto_approve defaults to true in build_test_agent, but make it explicit
        agent.auto_approve.store(true, Ordering::SeqCst);
        let (approval_tx, mut approval_rx) = mpsc::channel::<ApprovalRequest>(4);
        agent.approval_tx = Some(approval_tx);

        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::UserPrompt("auto".into()))
            .await
            .unwrap();

        // Verify tool execution did not go through approval
        let mut tool_ok = false;
        let mut saw_done = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::ToolResult { name, ok, .. } if name == "bash" => {
                    tool_ok = ok;
                }
                AgentEvent::Done => {
                    saw_done = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(tool_ok);
        assert!(saw_done);
        // Nothing arrived on approval_rx
        assert!(
            approval_rx.try_recv().is_err(),
            "approval channel should not be invoked when auto_approve=true"
        );

        drop(in_tx);
        let _ = handle.await;
    }

    /// Every way a turn can end, told to the asker by name. The same turns
    /// must leave no turn state in the registry, or the parent's row for this
    /// agent goes on showing work.
    #[tokio::test]
    async fn the_asker_learns_how_the_turn_ended() {
        let failed = |message: &str| TurnOutcome::Failed {
            message: message.into(),
        };
        let mid_answer = ProviderEvent::Error {
            message: "reset".into(),
        };
        let cases = [
            (
                "answer",
                vec![Step::Answer(vec![text("fine"), ProviderEvent::Done])],
                TurnOutcome::Answered,
                "fine",
            ),
            (
                "no connection",
                vec![Step::Refused("401")],
                failed("401"),
                "the turn failed: 401",
            ),
            (
                "error in mid-answer",
                vec![Step::Answer(vec![text("half"), mid_answer])],
                failed("reset"),
                "the turn failed: reset\npartial answer:\nhalf",
            ),
            (
                "limit",
                vec![Step::Answer(vec![bash("c1", "true"), ProviderEvent::Done])],
                failed("max tool-use iterations reached"),
                "the turn failed: max tool-use iterations reached",
            ),
            (
                "cancel while answering",
                vec![Step::Unfinished(vec![text("half")])],
                TurnOutcome::Cancelled,
                "turn was cancelled; no answer was produced\npartial answer:\nhalf",
            ),
            (
                "cancel during a tool",
                vec![Step::Answer(vec![
                    bash("c1", "exec sleep 2"),
                    ProviderEvent::Done,
                ])],
                TurnOutcome::Cancelled,
                "turn was cancelled; no answer was produced",
            ),
        ];
        for (name, steps, outcome, expected) in cases {
            let dir = tempfile::tempdir().unwrap();
            let (mut agent, cancel) = build_test_agent_with_cancel(
                Vec::new(),
                Agent::build_initial_history(&Persona::builtin_default()),
            );
            agent.provider = Box::new(StepProvider::new(steps));
            agent.config.runtime.max_tool_iterations = 1;
            agent.registry_dir = dir.path().to_path_buf();
            let mut entry = hand_over::testing::entry(1, &dir.path().join("a.sock"));
            entry.id = agent.id.clone();
            let _registered = crate::ipc::registry::RegistryHandle::register(dir.path(), &entry)
                .await
                .unwrap();
            let meta = dir.path().join(format!("{}.json", agent.id));

            let socket = dir.path().join("reply.sock");
            let mut server = crate::ipc::server::IpcServer::bind(socket.clone())
                .await
                .unwrap();
            let mut replies = server.take_rx().unwrap();
            let (in_tx, in_rx) = mpsc::channel(8);
            let (ev_tx, mut ev_rx) = mpsc::channel(256);
            let handle = tokio::spawn(agent.run(in_rx, ev_tx));
            in_tx
                .send(AgentInput::PeerPrompt {
                    from: AgentId::new(),
                    from_name: None,
                    text: "go".into(),
                    reply_to: Some(socket),
                })
                .await
                .unwrap();
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    AgentEvent::Text { .. } if name == "cancel while answering" => cancel.cancel(),
                    AgentEvent::ToolCall { .. } if name == "cancel during a tool" => {
                        let raw = std::fs::read_to_string(&meta).unwrap();
                        assert!(raw.contains("tool bash"), "{name}: {raw}");
                        cancel.cancel();
                    }
                    AgentEvent::Done => break,
                    _ => {}
                }
            }
            let raw = std::fs::read_to_string(&meta).unwrap();
            assert!(!raw.contains("\"turn\""), "{name}: {raw}");
            match replies.recv().await {
                Some(IpcMessage::PromptReply {
                    text, outcome: got, ..
                }) => {
                    assert_eq!(got, Some(outcome), "{name}");
                    assert_eq!(text, expected, "{name}");
                }
                other => panic!("{name}: {other:?}"),
            }
            drop(in_tx);
            handle.await.unwrap().unwrap();
        }
    }

    /// The answer breaks off after it has asked for tools. None is run, and each
    /// call still gets a result: without one the backends refuse every later
    /// request that carries this history.
    #[tokio::test]
    async fn a_failed_answer_leaves_no_tool_call_without_a_result() {
        let call = |id: &str| ProviderEvent::ToolUse {
            id: id.into(),
            name: "bash".into(),
            args: serde_json::json!({ "command": "true" }),
        };
        let broken = ProviderEvent::Error {
            message: "connection reset".into(),
        };
        let mut agent = build_test_agent(
            vec![vec![call("c1"), call("c2"), broken]],
            Agent::build_initial_history(&Persona::builtin_default()),
        );
        let (ev_tx, mut ev_rx) = mpsc::channel(32);
        agent.process_turn(&ev_tx, None, 1).await.unwrap();
        assert!(matches!(agent.outcome, TurnOutcome::Failed { .. }));
        let results: Vec<_> = agent
            .history
            .iter()
            .filter_map(|m| match m {
                Message::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } => Some((tool_use_id.as_str(), content.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            results,
            [
                ("c1", BROKEN_OFF_TOOL_OUTPUT),
                ("c2", BROKEN_OFF_TOOL_OUTPUT)
            ]
        );
        ev_rx.close();
        while let Some(ev) = ev_rx.recv().await {
            assert!(!matches!(ev, AgentEvent::ToolResult { .. }));
        }
    }

    /// Build the tool-call script both permission tests drive.
    fn bash_call(command: &str) -> Vec<Vec<ProviderEvent>> {
        vec![
            vec![
                ProviderEvent::ToolUse {
                    id: "call-perm".into(),
                    name: "bash".into(),
                    args: serde_json::json!({ "command": command }),
                },
                ProviderEvent::Done,
            ],
            vec![ProviderEvent::Done],
        ]
    }

    /// Run one turn and report what became of the `bash` call.
    async fn run_one_tool_call(
        mut agent: Agent,
    ) -> (Option<(bool, String)>, mpsc::Receiver<ApprovalRequest>) {
        let (approval_tx, approval_rx) = mpsc::channel::<ApprovalRequest>(4);
        agent.approval_tx = Some(approval_tx);
        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);
        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::UserPrompt("go".into()))
            .await
            .unwrap();

        let mut result = None;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::ToolResult { name, ok, output } if name == "bash" => {
                    result = Some((ok, output));
                }
                AgentEvent::Done => break,
                _ => {}
            }
        }
        drop(in_tx);
        let _ = handle.await;
        (result, approval_rx)
    }

    /// A `deny` rule outranks `auto_approve`.
    ///
    /// This is the single most important behaviour in the permissions feature.
    /// A deny list that `/auto on`, `--auto-approve-tools` or
    /// `[runtime] auto_approve_tools = true` can switch off is not a deny list —
    /// and a headless `serve` agent auto-approves unconditionally, so a deny is
    /// the *only* thing standing in front of it.
    #[tokio::test]
    async fn a_deny_rule_refuses_the_call_even_with_auto_approve_on() {
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let mut agent = build_test_agent(bash_call("rm -rf /tmp/whatever"), history);
        agent.auto_approve.store(true, Ordering::SeqCst);
        agent.permissions = Arc::new(crate::permissions::Ruleset::from_config(
            &crate::config::PermissionsConfig {
                deny: vec!["bash(rm:*)".into()],
                allow: Vec::new(),
                default_mode: None,
            },
        ));

        let (result, mut approval_rx) = run_one_tool_call(agent).await;
        let (ok, output) = result.expect("the call must be reported, not dropped");
        assert!(!ok, "a denied call must not report success");
        assert!(
            output.contains("denied by permission rule") && output.contains("bash(rm:*)"),
            "the model has to be told which rule refused it, or it retries: {output}"
        );
        assert!(
            approval_rx.try_recv().is_err(),
            "a deny is final: it is never offered to the user"
        );
    }

    /// An `allow` rule runs the call without an approval prompt while approval
    /// is otherwise on.
    #[tokio::test]
    async fn an_allow_rule_runs_the_call_without_asking() {
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let mut agent = build_test_agent(bash_call("echo allowed"), history);
        agent.auto_approve.store(false, Ordering::SeqCst);
        agent.permissions = Arc::new(crate::permissions::Ruleset::from_config(
            &crate::config::PermissionsConfig {
                deny: Vec::new(),
                allow: vec!["bash(echo:*)".into()],
                default_mode: None,
            },
        ));

        let (result, mut approval_rx) = run_one_tool_call(agent).await;
        let (ok, _) = result.expect("the call must be reported");
        assert!(ok, "an allowed call runs");
        assert!(
            approval_rx.try_recv().is_err(),
            "an allow rule means the prompt is skipped"
        );
    }

    /// In a sub-agent the main agent decides, whatever the rules read here say
    /// in favour of a call. A deny rule stays final and is not even asked about.
    #[tokio::test]
    async fn a_sub_agent_asks_despite_every_approval_it_has() {
        for (deny, asks) in [(vec![], true), (vec!["bash(echo:*)".to_string()], false)] {
            let history = Agent::build_initial_history(&Persona::builtin_default());
            let mut agent = build_test_agent(bash_call("echo hi"), history);
            agent.auto_approve.store(true, Ordering::SeqCst);
            agent.permissions = Arc::new(crate::permissions::Ruleset::from_config(
                &crate::config::PermissionsConfig {
                    deny,
                    allow: vec!["bash".into()],
                    default_mode: Some("allow".into()),
                },
            ));
            let (to_main, _main) = mpsc::unbounded_channel();
            agent.to_main = Some(to_main);
            let (approval_tx, mut approvals) = mpsc::channel::<ApprovalRequest>(4);
            agent.approval_tx = Some(approval_tx);
            let (in_tx, in_rx) = mpsc::channel(4);
            let (ev_tx, mut ev_rx) = mpsc::channel(32);
            in_tx
                .send(AgentInput::Assigned {
                    job: 1,
                    text: "go".into(),
                })
                .await
                .unwrap();
            drop(in_tx);
            let handle = tokio::spawn(agent.run(in_rx, ev_tx));
            let asked = approvals.recv().await;
            assert_eq!(asked.is_some(), asks);
            // Dropping the question unanswered is a no.
            drop(asked);
            let mut results = Vec::new();
            while let Some(ev) = ev_rx.recv().await {
                if let AgentEvent::ToolResult { ok, output, .. } = ev {
                    results.push((ok, output));
                }
            }
            handle.await.unwrap().unwrap();
            let expected = if asks {
                "user denied tool execution"
            } else {
                "denied by permission rule: bash(echo:*)"
            };
            assert_eq!(results, vec![(false, expected.to_string())]);
        }
    }

    /// The end of an assigned prompt goes to the main agent, unless the process
    /// is stopping: then nobody cancelled it, and the end of the link says so.
    #[tokio::test]
    async fn an_assigned_prompt_ends_with_its_outcome() {
        for (steps, cancelled, stopping, expected) in [
            (
                vec![Step::Answer(vec![text("whole"), ProviderEvent::Done])],
                false,
                false,
                Some((TurnOutcome::Answered, "whole")),
            ),
            (vec![], true, false, Some((TurnOutcome::Cancelled, ""))),
            (vec![], true, true, None),
        ] {
            let (mut agent, cancel) = build_test_agent_with_cancel(
                Vec::new(),
                Agent::build_initial_history(&Persona::builtin_default()),
            );
            agent.provider = Box::new(StepProvider::new(steps));
            agent.stopping.store(stopping, Ordering::SeqCst);
            let (to_main, mut main) = mpsc::unbounded_channel();
            agent.to_main = Some(to_main);
            if cancelled {
                cancel.cancel_own(1);
            }
            let (in_tx, in_rx) = mpsc::channel(4);
            let (ev_tx, mut ev_rx) = mpsc::channel(32);
            in_tx
                .send(AgentInput::Assigned {
                    job: 7,
                    text: "go".into(),
                })
                .await
                .unwrap();
            drop(in_tx);
            let handle = tokio::spawn(agent.run(in_rx, ev_tx));
            while ev_rx.recv().await.is_some() {}
            handle.await.unwrap().unwrap();
            assert_eq!(
                main.recv().await,
                expected.map(|(outcome, text)| ToMain::Done {
                    job: 7,
                    outcome,
                    text: text.into(),
                })
            );
        }
    }

    /// A prompt that already sits in the queue when the cancel is raised is
    /// answered truthfully instead of running a doomed turn: the shutdown
    /// path counts on this to drain the queue with real replies.
    #[tokio::test]
    async fn a_queued_peer_prompt_is_answered_without_a_turn_when_cancelled() {
        use crate::ipc::server::IpcServer;

        // No provider events: the prompt must never reach the provider.
        let (mut agent, _cancel) = build_test_agent_with_cancel(
            Vec::new(),
            Agent::build_initial_history(&Persona::builtin_default()),
        );
        // The GENUINE stopping shape: the session is shutting down (the same
        // flag the IPC server's front-door gate rejects new prompts with).
        // Only this — not a per-turn user cancel — refuses the queue.
        agent.stopping = Arc::new(AtomicBool::new(true));
        let reply_dir = tempfile::TempDir::new().unwrap();
        let reply_socket = reply_dir.path().join("reply.sock");
        let mut reply_server = IpcServer::bind(reply_socket.clone()).await.unwrap();
        let mut reply_rx = reply_server.take_rx().expect("rx available after bind");

        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, _ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("tester".into()),
                text: "hello".into(),
                reply_to: Some(reply_socket),
            })
            .await
            .unwrap();

        let received = tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx.recv())
            .await
            .expect("recv timeout")
            .expect("channel closed");
        match received {
            crate::ipc::IpcMessage::PromptReply { text, .. } => {
                assert!(
                    text.contains("message not processed"),
                    "expected the truthful skip reply, got: {text}"
                );
            }
            other => panic!("expected PromptReply, got {:?}", other),
        }

        drop(in_tx);
        drop(reply_server);
        let _ = handle.await;
    }

    /// The reported field shape — a cancel raised while the agent was IDLE
    /// left the token set (nothing unwinds, so the unwind-end clear never
    /// runs). The dequeued peer prompt must still process: the skip branch
    /// consults the session's stopping flag, never the per-turn token — a
    /// manually typed prompt may not be the only way back.
    #[tokio::test]
    async fn a_peer_prompt_processes_even_when_an_idle_cancel_left_the_token_set() {
        let scripts = vec![vec![
            ProviderEvent::Text {
                delta: "still responsive".into(),
            },
            ProviderEvent::Done,
        ]];
        let (agent, cancel) = build_test_agent_with_cancel(
            scripts,
            Agent::build_initial_history(&Persona::builtin_default()),
        );
        // The poisoned shape: raised with no turn in flight.
        cancel.cancel();

        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);
        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("parent".into()),
                text: "are you there?".into(),
                reply_to: None,
            })
            .await
            .unwrap();

        let mut saw_received = false;
        let mut saw_text = false;
        let mut saw_done = false;
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::Info { message } => {
                    saw_received |= message.contains("peer prompt received from");
                }
                AgentEvent::Text { delta } => saw_text |= delta == "still responsive",
                AgentEvent::Done => {
                    saw_done = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(
            saw_received,
            "the queued peer prompt should be received, not skipped by the stale token"
        );
        assert!(saw_text, "the prompt's turn should run to an answer");
        assert!(saw_done);

        drop(in_tx);
        let _ = handle.await;
    }
    #[tokio::test]
    async fn agent_sends_reply_for_peer_prompt_with_reply_to() {
        use crate::ipc::server::IpcServer;

        let scripts = vec![vec![
            ProviderEvent::Text {
                delta: "hello reply".into(),
            },
            ProviderEvent::Done,
        ]];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = build_test_agent(scripts, history);

        // Create a temporary reply socket
        let reply_dir = tempfile::TempDir::new().unwrap();
        let reply_socket = reply_dir.path().join("reply.sock");
        let mut reply_server = IpcServer::bind(reply_socket.clone()).await.unwrap();
        let mut reply_rx = reply_server.take_rx().expect("rx available after bind");

        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("tester".into()),
                text: "hello".into(),
                reply_to: Some(reply_socket),
            })
            .await
            .unwrap();

        // Consume events until Done
        while let Some(ev) = ev_rx.recv().await {
            if matches!(ev, AgentEvent::Done) {
                break;
            }
        }

        // Verify the PromptReply arrives on the reply socket
        let received = tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx.recv())
            .await
            .expect("recv timeout")
            .expect("channel closed");
        match received {
            crate::ipc::IpcMessage::PromptReply { text, .. } => {
                assert_eq!(text, "hello reply");
            }
            other => panic!("expected PromptReply, got {:?}", other),
        }

        drop(in_tx);
        drop(reply_server);
        let _ = handle.await;
    }

    /// Agent does not send a reply when reply_to is None.
    #[tokio::test]
    async fn agent_does_not_send_reply_for_peer_prompt_without_reply_to() {
        use crate::ipc::server::IpcServer;

        let scripts = vec![vec![
            ProviderEvent::Text {
                delta: "hello no reply".into(),
            },
            ProviderEvent::Done,
        ]];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = build_test_agent(scripts, history);

        // Create a temporary reply socket to verify nothing arrives
        let reply_dir = tempfile::TempDir::new().unwrap();
        let reply_socket = reply_dir.path().join("reply.sock");
        let mut reply_server = IpcServer::bind(reply_socket.clone()).await.unwrap();
        let mut reply_rx = reply_server.take_rx().expect("rx available after bind");

        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("tester".into()),
                text: "hello".into(),
                reply_to: None,
            })
            .await
            .unwrap();

        // Consume events until Done
        while let Some(ev) = ev_rx.recv().await {
            if matches!(ev, AgentEvent::Done) {
                break;
            }
        }

        // Verify no PromptReply arrives (timeout returns None)
        let result =
            tokio::time::timeout(std::time::Duration::from_millis(500), reply_rx.recv()).await;
        assert!(
            result.is_err() || matches!(result, Ok(None)),
            "no PromptReply should be sent when reply_to is None"
        );

        drop(in_tx);
        drop(reply_server);
        let _ = handle.await;
    }

    /// Agent reply includes all assistant text from multi-iteration turns.
    #[tokio::test]
    async fn agent_reply_includes_all_assistant_text() {
        use crate::ipc::server::IpcServer;

        // Turn 1: text "part1" + tool call
        // Turn 2: text "part2" + Done
        let scripts = vec![
            vec![
                ProviderEvent::Text {
                    delta: "part1".into(),
                },
                ProviderEvent::ToolUse {
                    id: "call-1".into(),
                    name: "bash".into(),
                    args: serde_json::json!({"command": "echo ok"}),
                },
                ProviderEvent::Done,
            ],
            vec![
                ProviderEvent::Text {
                    delta: "part2".into(),
                },
                ProviderEvent::Done,
            ],
        ];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = build_test_agent(scripts, history);

        let reply_dir = tempfile::TempDir::new().unwrap();
        let reply_socket = reply_dir.path().join("reply.sock");
        let mut reply_server = IpcServer::bind(reply_socket.clone()).await.unwrap();
        let mut reply_rx = reply_server.take_rx().expect("rx available after bind");

        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("tester".into()),
                text: "hello".into(),
                reply_to: Some(reply_socket),
            })
            .await
            .unwrap();

        // Consume events until Done
        while let Some(ev) = ev_rx.recv().await {
            if matches!(ev, AgentEvent::Done) {
                break;
            }
        }

        let received = tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx.recv())
            .await
            .expect("recv timeout")
            .expect("channel closed");
        match received {
            crate::ipc::IpcMessage::PromptReply { text, .. } => {
                assert_eq!(text, "part1\npart2");
            }
            other => panic!("expected PromptReply, got {:?}", other),
        }

        drop(in_tx);
        drop(reply_server);
        let _ = handle.await;
    }

    /// Agent reply for empty response is "(no text response)".
    #[tokio::test]
    async fn agent_reply_for_empty_response() {
        use crate::ipc::server::IpcServer;

        // Turn with only Done (no text)
        let scripts = vec![vec![ProviderEvent::Done]];
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let agent = build_test_agent(scripts, history);

        let reply_dir = tempfile::TempDir::new().unwrap();
        let reply_socket = reply_dir.path().join("reply.sock");
        let mut reply_server = IpcServer::bind(reply_socket.clone()).await.unwrap();
        let mut reply_rx = reply_server.take_rx().expect("rx available after bind");

        let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
        let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

        let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("tester".into()),
                text: "hello".into(),
                reply_to: Some(reply_socket),
            })
            .await
            .unwrap();

        // Consume events until Done
        while let Some(ev) = ev_rx.recv().await {
            if matches!(ev, AgentEvent::Done) {
                break;
            }
        }

        let received = tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx.recv())
            .await
            .expect("recv timeout")
            .expect("channel closed");
        match received {
            crate::ipc::IpcMessage::PromptReply { text, .. } => {
                assert_eq!(text, "(no text response)");
            }
            other => panic!("expected PromptReply, got {:?}", other),
        }

        drop(in_tx);
        drop(reply_server);
        let _ = handle.await;
    }
}
