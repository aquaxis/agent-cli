//! Claude Code provider.
//!
//! Drives the locally installed `claude` CLI as an agent-cli backend, so a
//! user who starts `agent-cli` gets Claude Code underneath, wrapped in
//! agent-cli's own layers (REPL, personas, peer IPC, logging).
//!
//! Two independent knobs select the shape of the integration:
//!
//! * **`mode`** — who owns the agent loop.
//!   - `"delegation"` (default): Claude Code runs its own tools and keeps its
//!     own session. Its `tool_use` blocks are **never** mapped to
//!     [`ProviderEvent::ToolUse`]; by the time such a block is observed the
//!     tool has already run inside Claude Code, so converting it would make
//!     the agent loop execute the same command a second time.
//!   - `"gateway"`: the backend is used as a chat endpoint. `--tools ""`
//!     disables Claude Code's built-in tools only, so `--strict-mcp-config`
//!     goes with it: without that flag the tools of the MCP servers in the
//!     user's Claude Code settings and account stay available. What is left
//!     are the servers `extra_args` names with `--mcp-config`, and the tools
//!     of agent-cli that `agent_tools` names.
//!
//! * **`transport`** — `"stream"` (default) adds `--include-partial-messages`
//!   for token-level streaming; `"oneshot"` leaves it out and yields the whole
//!   reply, taken from the `result` line, at the end of the turn.
//!
//! Every combination speaks JSON both ways (`--input-format stream-json
//! --output-format stream-json --verbose`): the prompt is one JSON line on
//! stdin, never an argument, so neither the argument-length limit nor the
//! process list sees it. `--output-format json` is not an option here — the
//! CLI refuses it together with JSON input.
//!
//! agent-cli's own tools (`agent_tools`, see [`crate::ai::hosted`]) are offered
//! in every combination, as an MCP server of the type `sdk`: Claude Code sends
//! its messages as `control_request` lines on stdout and takes the answers as
//! `control_response` lines on stdin, next to the prompts. A call becomes a
//! [`ProviderEvent::HostedCall`]; agent-cli runs the tool under its own rules
//! and approval while the turn goes on. Claude Code's allow rule for that one
//! server is given on the command line, because agent-cli is the one to ask.
//!
//! Only `delegation` + `stream` + `session = "persistent"` keeps a resident
//! child process, fed one JSON line per turn on stdin. Every other combination
//! spawns one child per turn: a stateful child that is also re-sent the whole
//! transcript would accumulate a duplicated history. The stdin of such a child
//! stays open until its `result` line has arrived; only then is it closed, so
//! that the child ends by itself.
//!
//! Observed against Claude Code `2.1.358`. The stream-json message shapes are
//! an implementation detail of that CLI, so parsing here ignores unknown line
//! types and unparsable lines rather than failing the turn.

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::Mutex;

use crate::ai::cli_child;
use crate::ai::hosted::{known_at_start, transcript, Fingerprint, Offer, Program};
use crate::ai::{
    join_system, join_user_since, Capabilities, EventStream, Message, Provider, ProviderContext,
    ProviderEvent, ToolSpec,
};
use crate::config::{Config, ConfigSource};
use crate::error::{AppError, Result};

mod child;
mod exchange;
mod lines;
mod settings;

use child::{spawn, ChildParts};
use exchange::{Exchange, Next};
use lines::is_lost_session;
use settings::{build_args, Mode, SessionAction, Settings, Transport, TurnPlan};

const DEFAULT_BIN: &str = "claude";

/// A UUID-v4-shaped identifier for `--session-id`, derived from a ULID so no
/// new dependency is needed.
fn new_session_uuid() -> String {
    let mut b = ulid::Ulid::new().0.to_be_bytes();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: Vec<String> = b.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        hex[0..4].concat(),
        hex[4..6].concat(),
        hex[6..8].concat(),
        hex[8..10].concat(),
        hex[10..16].concat()
    )
}

/// Resolve the configured executable: used as-is when it looks like a path,
/// otherwise searched on `PATH`.
pub(crate) fn resolve_bin(raw: &str) -> Result<PathBuf> {
    cli_child::resolve_bin(raw, "claude-cli", "Claude Code", "Install Claude Code")
}

/// Notices that reach the user once, however often their cause is met.
#[derive(Default)]
struct Notices(StdMutex<HashSet<String>>);

impl Notices {
    fn tell(&self, notice: String) {
        if let Ok(mut told) = self.0.lock() {
            if !told.contains(&notice) {
                tracing::warn!("{notice}");
                told.insert(notice);
            }
        }
    }
}

/// A resident child serving every turn (delegation + stream + persistent).
struct Session {
    parts: ChildParts,
    /// History entries already delivered to the child.
    sent: usize,
    /// System prompt the child was spawned with; a change forces a respawn.
    system: Option<String>,
    /// The tools it was offered; likewise.
    offered: Fingerprint,
}

/// The session a one-shot delegation turn can `--resume`.
struct Resumable {
    id: String,
    /// System prompt the session was started with. Another one (a new persona,
    /// a history compaction) starts a session of its own, as it does for the
    /// resident child.
    system: Option<String>,
    /// The tools it was offered; likewise.
    offered: Fingerprint,
}

pub struct ClaudeCodeProvider {
    pub(crate) settings: Settings,
    context: ProviderContext,
    session: Mutex<Option<Session>>,
    /// One-shot delegation: the session to `--resume`. Recorded only once a
    /// turn in it succeeded, taken out while a turn runs, and forgotten when
    /// that turn is cut short or Claude Code does not know the session.
    resume: Mutex<Option<Resumable>>,
    notices: Notices,
}

impl ClaudeCodeProvider {
    pub fn from_config(cfg: &Config, source: &ConfigSource) -> Result<Self> {
        // An absent [provider.claude-cli] section is fine: every key has a
        // default, and the backend needs no credentials of its own.
        let entry = cfg.start.cli_entry(cfg.provider.claude_code.as_ref());
        let bin = resolve_bin(entry.bin.as_deref().unwrap_or(DEFAULT_BIN))?;
        let settings = Settings::from_entry(&entry, bin)?;
        let provider = Self {
            settings,
            context: ProviderContext::new(source, None, None),
            session: Mutex::new(None),
            resume: Mutex::new(None),
            notices: Notices::default(),
        };
        if let Some(names) = &provider.settings.agent_tools {
            let (names, tools) = known_at_start(names, cfg);
            provider.select(Some(&names), &tools);
        }
        Ok(provider)
    }

    /// The tools of agent-cli this request offers.
    fn offer(&self, tools: &[ToolSpec]) -> Offer {
        self.select(self.settings.agent_tools.as_deref(), tools)
    }

    /// Select `names` from `tools` and tell what the user has to know about it.
    fn select(&self, names: Option<&[String]>, tools: &[ToolSpec]) -> Offer {
        let (offer, notices) =
            Offer::select(Program::ClaudeCode, names, !self.settings.no_tools(), tools);
        for notice in notices {
            self.notices.tell(notice);
        }
        offer
    }

    /// [`Self::error`] for a child whose output ended without a result.
    /// `offered` says whether it was given agent-cli's server: Claude Code
    /// refuses to start with one where an administrator manages the servers.
    fn ended(&self, stage: &str, mut detail: String, offered: bool) -> String {
        if offered && detail.contains("MCP config") {
            detail.push_str(
                "\n  hint       : agent_tools = [] in [provider.claude-cli] starts claude \
                 without agent-cli's own server",
            );
        }
        self.error(stage, detail)
    }

    fn error(&self, stage: &str, detail: impl fmt::Display) -> String {
        format!(
            "{stage}\n  binary     : {}\n  mode       : {}\n  transport  : {}\n  config     : {}\n  detail     : {detail}",
            self.settings.bin.display(),
            match self.settings.mode {
                Mode::Delegation => "delegation",
                Mode::Gateway => "gateway",
            },
            match self.settings.transport {
                Transport::Stream => "stream",
                Transport::OneShot => "oneshot",
            },
            self.context.config_path.display(),
        )
    }

    /// The arguments' variable part and the prompt text of a non-resident turn.
    async fn plan_for_child(
        &self,
        messages: &[Message],
        offer: &Offer,
    ) -> Result<(TurnPlan, String)> {
        let system = join_system(messages);
        let agent_server = offer.mcp_config();
        if self.settings.incremental() {
            // Delegation + oneshot + persistent: Claude Code holds the
            // transcript; carry it across processes with --session-id/--resume.
            let last = last_user(messages).ok_or_else(|| {
                AppError::provider("claude-cli", "no user message to send".to_string())
            })?;
            let offered = offer.fingerprint();
            let resume = self.resume.lock().await;
            let (session, text) = match resume
                .as_ref()
                .filter(|r| r.system == system && r.offered == offered)
            {
                Some(r) => (SessionAction::Resume(r.id.clone()), last),
                // A new session knows nothing yet, so it gets all there is.
                None => (
                    SessionAction::New(new_session_uuid()),
                    whole_conversation(messages),
                ),
            };
            Ok((
                TurnPlan {
                    system_prompt: system,
                    session,
                    agent_server,
                },
                text,
            ))
        } else {
            let (sys, body) = transcript(messages);
            Ok((
                TurnPlan {
                    system_prompt: sys.or(system),
                    session: SessionAction::None,
                    agent_server,
                },
                body,
            ))
        }
    }

    /// One child per turn: every combination but the resident one. The child
    /// belongs to the stream, so dropping the stream (a cancelled turn) kills
    /// it.
    async fn per_turn_stream(&self, messages: &[Message], offer: Offer) -> Result<EventStream<'_>> {
        let (plan, text) = self.plan_for_child(messages, &offer).await?;
        let args = build_args(&self.settings, &plan);
        let mut parts = spawn(&self.settings, &args)?;
        // Put back when the turn has ended by itself. A turn that is cut short
        // leaves its session in a state nobody knows, so the next one starts a
        // new session with the whole conversation; the old one stays on disk.
        self.resume.lock().await.take();
        let offered = offer.fingerprint();
        let mut exchange = Exchange::new(offer, &self.notices, &self.settings);
        let stream = async_stream::stream! {
            parts.input.send(user_line(&text));
            loop {
                match exchange.next(&mut parts).await {
                    Next::Event(ev) => yield ev,
                    Next::TimedOut => {
                        let _ = parts.child.start_kill();
                        yield ProviderEvent::Error { message: self.timed_out() };
                        break;
                    }
                    Next::ReadFailed(e) => {
                        yield ProviderEvent::Error { message: self.error("claude-cli: read failed", e) };
                        break;
                    }
                    Next::Ended => {
                        exchange.open.clear();
                        let detail = parts.ending(exchange.lines.stray.as_deref()).await;
                        self.note_end(plan, offered, Some(&detail)).await;
                        yield ProviderEvent::Error {
                            message: self.ended("claude-cli: ended without a result", detail, !exchange.offer.is_empty()),
                        };
                        break;
                    }
                    Next::Finished(events) => {
                        exchange.open.clear();
                        let failure = events.iter().find_map(|ev| match ev {
                            ProviderEvent::Error { message } => Some(message.as_str()),
                            _ => None,
                        });
                        self.note_end(plan, offered, failure).await;
                        // `Done` waits until the child has ended: the stream is
                        // dropped after it, which would cut off the child's
                        // saving of the session. Its stdin stays open until
                        // here: whether an earlier end of input lets the turn
                        // complete is not known.
                        for ev in events {
                            if !matches!(ev, ProviderEvent::Done) { yield ev; }
                        }
                        parts.finish().await;
                        break;
                    }
                }
            }
            yield ProviderEvent::Done;
        };
        Ok(Box::pin(stream))
    }

    /// A turn has ended by itself: say whether its session can be resumed. One
    /// it started counts only after a success; an older one unless Claude Code
    /// no longer has it, so that the next turn starts a new one with the whole
    /// conversation.
    async fn note_end(&self, plan: TurnPlan, offered: Fingerprint, failure: Option<&str>) {
        let id = match (plan.session, failure) {
            (SessionAction::New(id), None) => id,
            (SessionAction::Resume(id), failure) if !failure.is_some_and(is_lost_session) => id,
            _ => return,
        };
        *self.resume.lock().await = Some(Resumable {
            id,
            system: plan.system_prompt,
            offered,
        });
    }

    fn timed_out(&self) -> String {
        self.error(
            "claude-cli: turn timed out",
            format!("no result within {:?}", self.settings.turn_timeout),
        )
    }

    /// One resident child for the whole conversation, fed a JSON line per turn.
    ///
    /// The child is taken out of `self.session` for the turn and put back with
    /// the `result` line. A turn that ends in any other way, above all one whose
    /// stream is dropped because it was cancelled, takes the child with it: the
    /// rest of its answer would be read as the next turn's.
    async fn resident_turn(&self, messages: &[Message], offer: Offer) -> Result<EventStream<'_>> {
        let system = join_system(messages);
        let offered = offer.fingerprint();
        let mut guard = self.session.lock().await;

        // The system prompt and the tools are fixed when the child is started.
        let kept = guard
            .take()
            .filter(|s| s.system == system && s.offered == offered);
        let kept = kept.and_then(|mut s| match s.parts.child.try_wait() {
            Ok(Some(_)) => None,
            _ => Some(s),
        });
        let fresh = kept.is_none();
        let mut session = match kept {
            Some(session) => session,
            None => {
                let plan = TurnPlan {
                    system_prompt: system.clone(),
                    session: SessionAction::None,
                    agent_server: offer.mcp_config(),
                };
                let args = build_args(&self.settings, &plan);
                Session {
                    parts: spawn(&self.settings, &args)?,
                    sent: 0,
                    system,
                    offered,
                }
            }
        };

        // A new child knows nothing yet, so it gets all there is.
        let mut text = if fresh {
            whole_conversation(messages)
        } else {
            join_user_since(messages, session.sent)
        };
        if text.is_empty() {
            text = last_user(messages).ok_or_else(|| {
                AppError::provider("claude-cli", "no user message to send".to_string())
            })?;
        }
        session.sent = messages.len();

        let mut exchange = Exchange::new(offer, &self.notices, &self.settings);
        let stream = async_stream::stream! {
            // The guard rides along with the stream: one turn at a time per
            // provider, which is what one-process-one-agent already implies.
            let mut guard = guard;
            if !fresh {
                session.parts.settle(&exchange.offer).await;
            }
            session.parts.input.send(user_line(&text));
            loop {
                match exchange.next(&mut session.parts).await {
                    Next::Event(ev) => yield ev,
                    Next::TimedOut => {
                        drop(session);
                        yield ProviderEvent::Error { message: self.timed_out() };
                        break;
                    }
                    Next::ReadFailed(e) => {
                        drop(session);
                        yield ProviderEvent::Error { message: self.error("claude-cli: read failed", e) };
                        break;
                    }
                    Next::Ended => {
                        exchange.open.clear();
                        let detail = session.parts.ending(exchange.lines.stray.as_deref()).await;
                        drop(session);
                        yield ProviderEvent::Error {
                            message: self.ended("claude-cli: child exited", detail, !exchange.offer.is_empty()),
                        };
                        break;
                    }
                    Next::Finished(events) => {
                        // The child lives on and may still wait for them.
                        for open in exchange.open.drain(..) {
                            session.parts.input.send(open.call.answer("given up: the turn is over", true));
                        }
                        // Before the events: a consumer may stop at any of them.
                        *guard = Some(session);
                        for ev in events { yield ev; }
                        return;
                    }
                }
            }
            yield ProviderEvent::Done;
        };
        Ok(Box::pin(stream))
    }
}

/// The stdin frame for `--input-format stream-json`. Isolated so a change in
/// the CLI's expected shape is a one-line fix.
fn user_line(text: &str) -> String {
    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{"type": "text", "text": text}],
        },
    })
    .to_string()
}

/// The prompt that starts a new session: the user's words as they are as long
/// as nothing has been answered yet, otherwise the labelled transcript.
fn whole_conversation(messages: &[Message]) -> String {
    let answered = messages
        .iter()
        .any(|m| !matches!(m, Message::System { .. } | Message::User { .. }));
    if answered {
        transcript(messages).1
    } else {
        join_user_since(messages, 0)
    }
}

fn last_user(messages: &[Message]) -> Option<String> {
    messages.iter().rev().find_map(|m| match m {
        Message::User { content } => Some(content.clone()),
        _ => None,
    })
}

#[async_trait]
impl Provider for ClaudeCodeProvider {
    fn name(&self) -> &str {
        "claude-cli"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: self.settings.transport == Transport::Stream,
            // Claude Code's own, executed inside it, or those of agent-cli
            // that are offered to it.
            tool_use: self.settings.mode == Mode::Delegation || self.settings.may_offer(),
            thinking: self.settings.transport == Transport::Stream,
        }
    }

    fn model(&self) -> &str {
        self.settings.model.as_deref().unwrap_or("default")
    }

    async fn complete_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<EventStream<'_>> {
        let offer = self.offer(tools);
        if self.settings.resident() {
            self.resident_turn(messages, offer).await
        } else {
            self.per_turn_stream(messages, offer).await
        }
    }

    async fn reset_conversation(&self) {
        // Dropping the resident child kills it; what it was sent is counted
        // with it.
        *self.session.lock().await = None;
        *self.resume.lock().await = None;
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ai/claude_code.rs"]
mod tests;
