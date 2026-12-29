//! The agent task: one conversation with a provider. The loop and its inputs
//! are here, a turn is in `turn`, and what a turn consists of beside it.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::ai::{Message, Provider};
use crate::config::{Config, ConfigSource};
use crate::error::Result;
use crate::id::AgentId;
use crate::ipc::link::ToMain;
use crate::ipc::TurnOutcome;
use crate::log::{ConversationLog, LogEvent};
use crate::persona::Persona;
use crate::tools::ToolRegistry;

mod answer;
mod approval;
mod call;
mod cancel;
mod compaction;
mod event;
mod hosted;
mod turn;

pub use approval::{ApprovalRequest, Verdict};
pub use cancel::CancelToken;
pub use event::{peer_context_text, AgentEvent, AgentInput, ContextSource};
pub use turn::ITERATION_LIMIT_REACHED;

/// How long a `--exit-when-idle` agent keeps draining its queue after it has
/// raised `stopping` for its quiet exit. It covers an input the IPC server
/// accepted (and acked) just before the flag went up but that is still being
/// handed over (conn task -> IPC channel -> forwarder -> the input queue: two
/// in-process channel hops). Anything arriving in the window is served and the
/// window starts again; the exit happens only after a window with no input.
const QUIET_EXIT_SETTLE: std::time::Duration = std::time::Duration::from_millis(250);

/// The agent's inputs in the order of their arrival.
struct Inbox {
    rx: mpsc::Receiver<AgentInput>,
    /// Taken from `rx` during a turn, but to be handled after it.
    waiting: VecDeque<AgentInput>,
}

impl Inbox {
    fn new(rx: mpsc::Receiver<AgentInput>) -> Self {
        Self {
            rx,
            waiting: VecDeque::new(),
        }
    }

    async fn next(&mut self) -> Option<AgentInput> {
        match self.waiting.pop_front() {
            Some(input) => Some(input),
            None => self.rx.recv().await,
        }
    }

    /// The quiet-check of `--exit-when-idle`: no input is waiting, so the work
    /// is done and the quiet exit may begin. Whether the sender side is still
    /// alive does not matter: a serve-mode agent's channel never closes while
    /// the session runs.
    fn is_empty(&self) -> bool {
        self.waiting.is_empty() && self.rx.is_empty()
    }

    /// Take out the peers' reports that have arrived. One behind a `/clear`
    /// stays: added now, it would be cleared.
    fn take_reports(&mut self) -> VecDeque<AgentInput> {
        while let Ok(input) = self.rx.try_recv() {
            self.waiting.push_back(input);
        }
        let is_clear = |input: &AgentInput| matches!(input, AgentInput::ClearHistory);
        let clear = self.waiting.iter().position(is_clear);
        let mut behind = self.waiting.split_off(clear.unwrap_or(self.waiting.len()));
        let is_report = |input: &AgentInput| {
            let from_peer = |source: &ContextSource| matches!(source, ContextSource::Peer { .. });
            matches!(input, AgentInput::Context { source, .. } if from_peer(source))
        };
        let (reports, others) = self.waiting.drain(..).partition(is_report);
        self.waiting = others;
        self.waiting.append(&mut behind);
        reports
    }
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
    /// The notices of the latest turn about answers that were cut off although
    /// it went on.
    pub cut_off: Vec<String>,
}

impl Agent {
    pub fn build_initial_history(persona: &Persona) -> Vec<Message> {
        vec![Message::System {
            content: persona.to_system_prompt(),
        }]
    }

    pub async fn run(
        mut self,
        input_rx: mpsc::Receiver<AgentInput>,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<()> {
        let mut inbox = Inbox::new(input_rx);
        let own_log = self.log.take();
        let log = own_log.as_ref();
        // `--exit-when-idle`: set once the flagged agent has found its queue
        // empty after an input and shut the IPC front door (`stopping`). From
        // then on the loop only drains what was accepted before the door
        // closed, then ends (see the quiet-check below the match).
        let mut closing = false;
        // Number of the user's own turns so far; see `CancelToken`.
        let mut own_turns = 0usize;
        while let Some(msg) = Self::next_input(&mut inbox, closing, log).await {
            match msg {
                AgentInput::UserPrompt(text) => {
                    own_turns += 1;
                    self.answer_user(&event_tx, log, own_turns, text, &mut inbox)
                        .await?;
                }
                AgentInput::Assigned { job, text } => {
                    own_turns += 1;
                    self.answer_user(&event_tx, log, own_turns, text.clone(), &mut inbox)
                        .await?;
                    self.report_job(job, &text);
                }
                AgentInput::PeerPrompt {
                    from,
                    from_name,
                    text,
                    reply_to,
                } => {
                    if let Some(l) = log {
                        l.write(LogEvent::PeerPrompt {
                            from: from.as_str(),
                            text: &text,
                        })
                        .await
                        .ok();
                    }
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
                        self.skip_peer(&event_tx, log, &from, reply_to).await;
                        continue;
                    }
                    let header = match &from_name {
                        Some(n) => format!("[peer prompt from {} ({})]", n, from.as_str()),
                        None => format!("[peer prompt from {}]", from.as_str()),
                    };
                    let prompt = format!("{header}\n{text}");
                    self.answer_peer(&event_tx, log, &from, prompt, reply_to, &mut inbox)
                        .await?;
                }
                AgentInput::SetSystemPrompt(prompt) => {
                    self.set_system_prompt(&event_tx, prompt).await;
                }
                AgentInput::ClearHistory => self.clear_history(&event_tx).await,
                AgentInput::Context { text, source } => {
                    self.add_context(&event_tx, log, text, &source).await;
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
            // nothing arriving (`next_input`). The owner's join / the
            // serve loop's quiet-exit arm follows the agent task's end.
            if self.exit_when_idle && !closing && inbox.is_empty() {
                self.stopping.store(true, Ordering::SeqCst);
                closing = true;
            }
        }
        Ok(())
    }

    /// The next input; `None` ends the session. An agent that is `closing`
    /// waits no longer than `QUIET_EXIT_SETTLE` for it.
    async fn next_input(
        inbox: &mut Inbox,
        closing: bool,
        log: Option<&ConversationLog>,
    ) -> Option<AgentInput> {
        if !closing {
            return inbox.next().await;
        }
        match tokio::time::timeout(QUIET_EXIT_SETTLE, inbox.next()).await {
            Ok(Some(msg)) => Some(msg),
            // Nothing was in flight (or the channel closed): the work is done.
            Ok(None) | Err(_) => {
                if let Some(l) = log {
                    l.write(LogEvent::System {
                        message: "input quiet: the agent's work is complete; ending the session (exit-when-idle)",
                    })
                    .await
                    .ok();
                }
                None
            }
        }
    }

    /// Run the user's own turn number `own` on the prompt `text`.
    async fn answer_user(
        &mut self,
        event_tx: &mpsc::Sender<AgentEvent>,
        log: Option<&ConversationLog>,
        own: usize,
        text: String,
        inbox: &mut Inbox,
    ) -> Result<()> {
        if let Some(l) = log {
            l.write(LogEvent::User { text: &text }).await.ok();
        }
        self.history.push(Message::User { content: text });
        self.process_turn(event_tx, log, own, inbox).await
    }

    /// Tell the main agent how the turn for its `job` ended.
    fn report_job(&self, job: u64, prompt: &str) {
        // A turn cut short because this process is stopping was not cancelled
        // by the user. The end of the link reports it.
        let stopped =
            self.outcome == TurnOutcome::Cancelled && self.stopping.load(Ordering::SeqCst);
        if let Some(main) = self.to_main.as_ref().filter(|_| !stopped) {
            let _ = main.send(ToMain::Done {
                job,
                outcome: self.outcome.clone(),
                text: self.turn_text(prompt),
            });
        }
    }

    /// Refuse a peer's prompt because this agent is stopping.
    async fn skip_peer(
        &self,
        event_tx: &mpsc::Sender<AgentEvent>,
        log: Option<&ConversationLog>,
        from: &AgentId,
        reply_to: Option<PathBuf>,
    ) {
        if let Some(l) = log {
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
                cut_off: Vec::new(),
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
                message: format!("prompt from {} skipped: agent is stopping", from.as_str()),
            })
            .await
            .ok();
    }

    /// Run a turn for a peer and send it the answer, if it waits for one.
    async fn answer_peer(
        &mut self,
        event_tx: &mpsc::Sender<AgentEvent>,
        log: Option<&ConversationLog>,
        from: &AgentId,
        prompt: String,
        reply_to: Option<PathBuf>,
        inbox: &mut Inbox,
    ) -> Result<()> {
        self.history.push(Message::User {
            content: prompt.clone(),
        });
        let _ = event_tx
            .send(AgentEvent::Info {
                message: format!("peer prompt received from {}", from.as_str()),
            })
            .await;
        let _ = event_tx.send(AgentEvent::PeerTurn).await;
        self.process_turn(event_tx, log, 0, inbox).await?;

        if let Some(reply_socket) = reply_to {
            let reply = crate::ipc::IpcMessage::PromptReply {
                from: self.id.clone(),
                text: self.outcome.reply_text(&self.turn_text(&prompt)),
                outcome: Some(self.outcome.clone()),
                cut_off: self.cut_off.clone(),
            };
            if let Err(e) = crate::ipc::client::send(&reply_socket, &reply).await {
                tracing::warn!(
                    error = %e,
                    "failed to send PromptReply to {}",
                    reply_socket.display()
                );
            }
        }
        Ok(())
    }

    async fn set_system_prompt(&mut self, event_tx: &mpsc::Sender<AgentEvent>, prompt: String) {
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

    /// Rebuild the initial history (System only) from the current persona.
    /// To replace the persona, use SetSystemPrompt separately.
    async fn clear_history(&mut self, event_tx: &mpsc::Sender<AgentEvent>) {
        let removed = self
            .history
            .iter()
            .filter(|m| !matches!(m, Message::System { .. }))
            .count();
        self.history = Agent::build_initial_history(&self.persona);
        // A backend with a session of its own would otherwise go on with the
        // conversation that was just cleared.
        self.provider.reset_conversation().await;
        let _ = event_tx
            .send(AgentEvent::Info {
                message: format!(
                    "conversation history cleared ({removed} message(s) removed; persona retained)"
                ),
            })
            .await;
    }

    /// Context only: the conversation grows by one message and no turn is run —
    /// no request to the provider, no answer. A `!` command stays silent; a
    /// peer's report announces itself in one line, since a result that produced
    /// nothing on screen is indistinguishable from a lost one.
    async fn add_context(
        &mut self,
        event_tx: &mpsc::Sender<AgentEvent>,
        log: Option<&ConversationLog>,
        text: String,
        source: &ContextSource,
    ) {
        match source {
            ContextSource::Shell { command, status } => {
                if let Some(l) = log {
                    let _ = l
                        .write(LogEvent::Shell {
                            command,
                            status,
                            output: &text,
                        })
                        .await;
                }
            }
            ContextSource::Peer { from, from_name } => {
                if let Some(l) = log {
                    let _ = l
                        .write(LogEvent::PeerContext {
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
}

#[cfg(test)]
#[path = "../tests/unit/agent.rs"]
mod tests;
