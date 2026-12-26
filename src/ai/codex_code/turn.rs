//! One turn on the app-server: its requests and the reading of its
//! notifications.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::link::{LinkGuard, LinkState};
use super::rpc::{refusal, refused_call, turn_id_of, Incoming, MethodName, RpcError, TOOL_CALL};
use super::settings::{approval_param, args_set_approval_policy, Settings};
use super::spacing::Spacing;
use super::{CodexCodeProvider, SessionAction};
use crate::ai::cli_child::TurnClock;
use crate::ai::hosted::Offer;
use crate::ai::{EventStream, Message, ProviderEvent, ToolSpec};
use crate::error::Result;

/// Parse `thread/start`'s reply: the thread object carries the id.
fn thread_id_of(reply: &Value) -> Option<String> {
    reply
        .get("thread")
        .and_then(|t| t.get("id"))
        .and_then(|i| i.as_str())
        .map(|s| s.to_string())
}

/// Parse one turn item: `{"type": .., "text": ..}` (agentMessage carries
/// `text`; other types are classified by the item's `type` field).
fn item_of(params: &Value) -> Option<&Value> {
    params.get("item")
}

fn item_type(item: &Value) -> &str {
    item.get("type").and_then(|t| t.as_str()).unwrap_or("")
}

fn item_text(item: &Value) -> &str {
    item.get("text").and_then(|t| t.as_str()).unwrap_or("")
}

/// The turn's status in a `turn/completed` notification.
fn turn_status(params: &Value) -> &str {
    params
        .get("turn")
        .and_then(|t| t.get("status"))
        .and_then(|s| s.as_str())
        .unwrap_or("")
}

/// The terminal error message of a failed turn in `turn/completed`.
fn turn_error_text(params: &Value) -> Option<String> {
    params
        .get("turn")
        .and_then(|t| t.get("error"))
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
        .map(|s| s.to_string())
}

/// What a notification does to the turn that reads it.
enum TurnEvent {
    /// Reply text (token-grain delta or a deduplicated replay) of a message.
    Text { item: String, delta: String },
    /// The turn is over; the error when it did not succeed.
    Ended(std::result::Result<(), String>),
}

/// One turn's view of the notifications.
struct TurnReader {
    thread: String,
    turn: String,
    /// Reply item ids whose text was already emitted in full.
    items: HashSet<String>,
    /// Item ids whose text crossed (at least partly) as deltas; a later
    /// completed-item replay of the same id is swallowed whole.
    delta_ids: HashSet<String>,
    /// The latest `error` codex did not announce a retry for: the reason, if
    /// the turn then fails or never ends.
    last_error: Option<String>,
}

impl TurnReader {
    fn new(thread: String, turn: String) -> Self {
        Self {
            thread,
            turn,
            items: HashSet::new(),
            delta_ids: HashSet::new(),
            last_error: None,
        }
    }

    /// Whether a notification is about this turn. Codex runs agents of its own
    /// in other threads, and they report over the same link. The protocol
    /// requires the ids; one that is missing does not exclude.
    fn owns(&self, params: &Value) -> bool {
        let thread = params.get("threadId").and_then(|t| t.as_str());
        thread.is_none_or(|t| t == self.thread) && turn_id_of(params).is_none_or(|t| t == self.turn)
    }

    fn feed(&mut self, name: MethodName, params: &Value) -> Option<TurnEvent> {
        if !self.owns(params) {
            return None;
        }
        match name {
            MethodName::AgentDelta => {
                // Token-grain reply text; params keys probed as
                // {threadId, turnId, itemId, delta}.
                let delta = params.get("delta").and_then(|d| d.as_str())?;
                let item = params.get("itemId").and_then(|i| i.as_str()).unwrap_or("");
                // The deltas only mark the item's presence — a later
                // completed-item replay is swallowed for it. Consecutive
                // chunk contents are NOT deduped: two chunks of a reply can
                // have identical text, and dropping one would truncate it.
                self.delta_ids.insert(item.to_string());
                Some(TurnEvent::Text {
                    item: item.to_string(),
                    delta: delta.to_string(),
                })
            }
            MethodName::ItemCompleted => {
                // A completed item replays whole text; when its text already
                // crossed as deltas (or was replayed before) the text is
                // swallowed — emitting it again would duplicate the reply.
                let item = item_of(params)?;
                if item_type(item) != "agentMessage" {
                    return None;
                }
                let text = item_text(item);
                let id = item.get("id").and_then(|i| i.as_str()).unwrap_or(text);
                let first = self.items.insert(id.to_string());
                if !first || self.delta_ids.contains(id) || text.is_empty() {
                    return None;
                }
                Some(TurnEvent::Text {
                    item: id.to_string(),
                    delta: text.to_string(),
                })
            }
            // Settled by the link, which holds the open calls.
            MethodName::RequestResolved => None,
            MethodName::TurnCompleted => {
                let status = turn_status(params);
                if status == "completed" {
                    if let Some(error) = self.last_error.take() {
                        tracing::warn!(target: "agent_cli::ai::codex_code", %error, "codex reported an error in a turn that completed");
                    }
                    return Some(TurnEvent::Ended(Ok(())));
                }
                let status = if status.is_empty() { "unknown" } else { status };
                Some(TurnEvent::Ended(Err(
                    match turn_error_text(params).or_else(|| self.last_error.take()) {
                        Some(msg) => format!("codex: {msg} (turn {status})"),
                        None => format!("codex-cli: turn ended with status {status}"),
                    },
                )))
            }
            MethodName::Error => {
                let msg = params
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("codex reported an error");
                if params.get("willRetry").and_then(|w| w.as_bool()) == Some(true) {
                    // Any error event would mark the whole turn as failed.
                    tracing::warn!(target: "agent_cli::ai::codex_code", error = %msg, "codex retries after an error");
                } else {
                    self.last_error = Some(msg.to_string());
                }
                None
            }
        }
    }
}

/// The params every thread request carries. Sent on every resume too: a new
/// child knows nothing of the last one's settings.
pub(super) fn thread_params(settings: &Settings, cwd: &Path) -> Value {
    let mut p = json!({ "cwd": cwd });
    if settings.bypass_sandbox_and_approvals {
        p["sandbox"] = json!("danger-full-access");
        p["approvalPolicy"] = json!("never");
    } else {
        p["sandbox"] = json!(settings.sandbox);
        match &settings.approval_policy {
            Some(policy) => p["approvalPolicy"] = approval_param(policy),
            // What `codex exec` runs with unless the user's codex config
            // names an automatic reviewer; the app-server would ask.
            None if !args_set_approval_policy(&settings.extra_args) => {
                p["approvalPolicy"] = json!("never");
            }
            None => {}
        }
    }
    if !settings.add_dir.is_empty() {
        // The list replaces the default, which is the working directory alone.
        // The user's own `writable_roots` stay in force beside it. Only
        // absolute paths are accepted.
        let roots: Vec<PathBuf> = std::iter::once(cwd.to_path_buf())
            .chain(settings.add_dir.iter().map(|dir| cwd.join(dir)))
            .collect();
        p["runtimeWorkspaceRoots"] = json!(roots);
    }
    if let Some(model) = &settings.model {
        p["model"] = json!(model);
    }
    p
}

/// The request that opens the thread of a turn.
struct ThreadRequest {
    method: &'static str,
    params: Value,
    /// It offers the tools of agent-cli.
    offering: bool,
}

impl ThreadRequest {
    fn new(settings: &Settings, session: &SessionAction, offer: &Offer) -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut params = thread_params(settings, &cwd);
        let method = match session {
            SessionAction::Resume(id) => {
                params["threadId"] = json!(id);
                // The past turns would be sent back for nothing.
                params["excludeTurns"] = json!(true);
                "thread/resume"
            }
            SessionAction::None => {
                params["ephemeral"] = json!(true);
                "thread/start"
            }
            SessionAction::New => "thread/start",
        };
        // A resumed thread has them from its start.
        let mut offering = false;
        if method == "thread/start" {
            if let Some(tools) = offer.dynamic_tools() {
                params["dynamicTools"] = tools;
                offering = true;
            }
        }
        Self {
            method,
            params,
            offering,
        }
    }
}

impl CodexCodeProvider {
    pub(super) async fn app_server_turn(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<EventStream<'_>> {
        let offer = self.offer(tools);
        let experimental = !self.settings.add_dir.is_empty() || !offer.is_empty();
        let (link, resident) = self.open_link(experimental).await?;
        let offered = (!offer.is_empty()).then(|| offer.fingerprint());
        let plan = self.plan_for_turn(messages, offered).await?;
        let request = ThreadRequest::new(&self.settings, &plan.session, &offer);
        let ephemeral = plan.session == SessionAction::None;
        let stream = async_stream::stream! {
            let mut link = link;
            link.clock = TurnClock::start(self.settings.turn_timeout);

            // --- Thread resolution -------------------------------------------
            let respawn = resident.then_some(experimental);
            let answer = match self.request_thread(&mut link, &request, respawn).await {
                Ok(answer) => answer,
                Err(e) => {
                    yield ProviderEvent::Error { message: e.to_string() };
                    yield ProviderEvent::Done;
                    return;
                }
            };
            for line in link.take_refusals() {
                yield ProviderEvent::Text { delta: format!("{line}\n") };
            }
            let thread = match self.opened_thread(&request, answer).await {
                Ok(thread) => thread,
                Err(message) => {
                    yield ProviderEvent::Error { message };
                    yield ProviderEvent::Done;
                    return;
                }
            };

            // --- The turn ----------------------------------------------------
            let turn = match self.start_turn(&mut link, &thread, &plan.prompt).await {
                Ok(turn) => turn,
                Err(NotStarted { refusals, message }) => {
                    for line in refusals {
                        yield ProviderEvent::Text { delta: format!("{line}\n") };
                    }
                    yield ProviderEvent::Error { message };
                    yield ProviderEvent::Done;
                    return;
                }
            };
            // The answer is the commit point: codex has taken the text.
            self.commit_delivery(plan.delivered, plan.system, plan.offered).await;

            // --- Notifications until the turn's end --------------------------
            let mut reader = TurnReader::new(thread, turn);
            let mut spacing = Spacing::new();
            let failure = loop {
                match link.next().await {
                    Ok(Incoming::Refused(line)) => {
                        yield ProviderEvent::Text { delta: spacing.line(&line) };
                    }
                    Ok(Incoming::Call(id, params)) => {
                        if let Some(ev) = take_call(&mut link, &offer, &reader, &mut spacing, id, &params) {
                            yield ev;
                        }
                    }
                    Ok(Incoming::Notice(name, params)) => match reader.feed(name, &params) {
                        None => {}
                        Some(TurnEvent::Text { item, delta }) => {
                            yield ProviderEvent::Text { delta: spacing.text(&item, delta) };
                        }
                        Some(TurnEvent::Ended(result)) => {
                            link.turn_ended();
                            if result.is_ok() && !ephemeral {
                                self.record_thread(&reader.thread).await;
                            }
                            break result.err();
                        }
                    },
                    Err(e) => break Some(self.link_failed(e, reader.last_error.as_deref()).await),
                }
            };
            if let Some(message) = failure {
                yield ProviderEvent::Error { message };
            }
            yield ProviderEvent::Done;
        };
        Ok(Box::pin(stream))
    }

    /// Send the thread request. A resident child can die after `open_link` last
    /// looked. This leg starts no turn, so it is repeated once on a new child,
    /// which `respawn` asks for with the value of `experimental`; `None` when
    /// the child is new already. The outer error is that of the new child.
    async fn request_thread(
        &self,
        link: &mut LinkGuard,
        request: &ThreadRequest,
        respawn: Option<bool>,
    ) -> Result<std::result::Result<Value, RpcError>> {
        let answer = link.call(request.method, request.params.clone()).await;
        match (respawn, &answer) {
            (Some(experimental), Err(e)) if e.link_was_dead() => {
                link.set_server(Some(self.open_server(experimental).await?));
                Ok(link.call(request.method, request.params.clone()).await)
            }
            _ => Ok(answer),
        }
    }

    /// The thread the answer names, or the message for the user.
    async fn opened_thread(
        &self,
        request: &ThreadRequest,
        answer: std::result::Result<Value, RpcError>,
    ) -> std::result::Result<String, String> {
        let method = request.method;
        let e = match answer {
            Ok(reply) => {
                return thread_id_of(&reply).ok_or_else(|| {
                    self.error(
                        &format!("codex-cli: {method} carried no thread id"),
                        "the reply had no thread.id",
                    )
                })
            }
            Err(e) => e,
        };
        if e.thread_lost() {
            self.clear_thread().await;
        }
        let mut message = self.rpc_error(method, &e);
        if request.offering && matches!(e, RpcError::Refused(_)) && !e.unknown_method(method) {
            message.push_str(
                "\n  way back   : if the tools of agent-cli are the reason, set \
                 [provider.codex-cli] agent_tools = [] to offer none",
            );
        }
        Err(message)
    }

    /// Send `turn/start`. On success the link is marked as running the turn, so
    /// that dropping it from here on stops the turn in codex.
    async fn start_turn(
        &self,
        link: &mut LinkGuard,
        thread: &str,
        prompt: &str,
    ) -> std::result::Result<String, NotStarted> {
        let params = json!({
            "threadId": thread,
            "input": [{ "type": "text", "text": prompt }],
        });
        match link.call("turn/start", params).await {
            Ok(reply) => match reply.pointer("/turn/id").and_then(|id| id.as_str()) {
                Some(id) => {
                    link.state = LinkState::Running {
                        thread: thread.to_string(),
                        turn: id.to_string(),
                    };
                    Ok(id.to_string())
                }
                // A turn runs that could be neither followed nor stopped.
                None => {
                    link.set_server(None);
                    self.clear_thread().await;
                    Err(NotStarted {
                        refusals: Vec::new(),
                        message: self.error(
                            "codex-cli: turn/start carried no turn id",
                            "the reply had no turn.id",
                        ),
                    })
                }
            },
            Err(e) => {
                // Refused: no turn runs, and the link stays. Anything else
                // left the server's state unknown, and the link is gone.
                // Either way the turn is not committed, so the thread is
                // cleared and the next leg re-sends everything.
                self.clear_thread().await;
                Err(NotStarted {
                    refusals: link.take_refusals(),
                    message: self.rpc_error("turn/start", &e),
                })
            }
        }
    }

    /// The message for a link that failed in the middle of the turn. It is
    /// dropped by then, which ends the child and the turn. After a time limit
    /// the thread is cleared, too: what the turn left in it is unknown. A thread
    /// recorded before a lost link stays, and a new child resumes it.
    async fn link_failed(&self, e: RpcError, codex_said: Option<&str>) -> String {
        let (stage, detail) = match e {
            RpcError::TimedOut(_) => {
                self.clear_thread().await;
                (
                    "codex-cli: turn timed out",
                    format!("no terminal state within {:?}", self.settings.turn_timeout),
                )
            }
            RpcError::Malformed(tail) => (
                "codex-cli: app-server link sent an unparsable line",
                format!("the JSON stream is corrupt. {tail}"),
            ),
            RpcError::Lost(tail) | RpcError::Write(tail) => (
                "codex-cli: app-server link lost mid-turn",
                format!("the child exited. {tail}"),
            ),
            other => (
                "codex-cli: app-server link lost mid-turn",
                other.describe("turn/completed"),
            ),
        };
        let detail = match codex_said {
            Some(cause) => format!("{detail}\n  codex said : {cause}"),
            None => detail,
        };
        self.error(stage, detail)
    }
}

/// Why no turn runs after `turn/start`: the lines about refused requests, and
/// the error.
struct NotStarted {
    refusals: Vec<String>,
    message: String,
}

/// Judge a tool call of codex: pass it on to the agent loop, or refuse it and
/// say so. `None` for a repeated one.
fn take_call(
    link: &mut LinkGuard,
    offer: &Offer,
    reader: &TurnReader,
    spacing: &mut Spacing,
    id: Value,
    params: &Value,
) -> Option<ProviderEvent> {
    let call = if offer.is_empty() {
        Err(refused_call())
    } else {
        offer.codex_call(params, &reader.thread, &reader.turn)
    };
    match call {
        Ok(call) => link.is_first(&id).then(|| link.host(id, call)),
        Err(answer) => {
            link.answer(&id, answer);
            let line = refusal(TOOL_CALL, params).1;
            Some(ProviderEvent::Text {
                delta: spacing.line(&line),
            })
        }
    }
}
