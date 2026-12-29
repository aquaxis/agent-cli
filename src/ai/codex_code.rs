//! Codex CLI provider.
//!
//! Drives the locally installed `codex` CLI as an agent-cli backend, so a
//! user who starts `agent-cli` gets OpenAI Codex underneath, wrapped in
//! agent-cli's own layers (REPL, personas, peer IPC, logging). This module is
//! the codex-CLI sibling of [`crate::ai::claude_code`]: the same delegation
//! rule, the same stream-driven child, a deliberately smaller flag surface —
//! codex exposes no system-prompt flags, and a different session mechanism
//! (codex's own threads, resumed by id).
//!
//! The JSONL event shapes of `codex exec` (`thread.started` / `turn.started` /
//! `item.*` / `turn.failed`), observed against Codex CLI `0.166.0`, are an
//! implementation detail of that CLI; parsing ignores unknown types and
//! unparsable lines rather than failing the turn.
//!
//! ## App-server mode (the default) — JSON in both directions
//!
//! `codex exec` has JSON for its output only, so the default wire is JSON-RPC
//! 2.0, newline-delimited over stdio, with one **resident**
//! `codex app-server --listen stdio://` child. Checked against codex-cli
//! 0.167.0:
//!
//! * `initialize` (`clientInfo{name,version}`), then the `initialized`
//!   notification — once per link. `capabilities.experimentalApi` is asked for
//!   only when `add_dir` is set or tools are offered, because
//!   `runtimeWorkspaceRoots` and `dynamicTools` need it;
//! * first turn: `thread/start` `{cwd, sandbox, approvalPolicy, model?,
//!   dynamicTools?}` —
//!   later turns of a persistent session: `thread/resume` `{threadId,
//!   excludeTurns:true, …}` — a `session = "ephemeral"` turn: `thread/start`
//!   with `ephemeral:true` (a fresh thread every turn, never recorded);
//! * every turn: `turn/start` `{threadId, input:[{type:"text",…}]}`, whose
//!   answer carries the turn id;
//! * the turn ends at the `turn/completed` notification **of that turn id** and
//!   nowhere else. A failed turn sends `error` first and `turn/completed`
//!   after it; ending at the first would leave the second to end the next
//!   turn. Messages of other threads and turns are ignored. The thread id is
//!   recorded only after a completed turn.
//!
//! Replies are correlated by request `id`; server notifications are mapped by
//! method. `item/agentMessage/delta` gives token-grain reply text (richer
//! than the exec wire) and the completed-turn items replay any text that
//! never crossed as a delta — the two together are deduplicated per item.
//! The delegation rule is unchanged: the server's own tool items are observed
//! but never converted to tool use — the command already ran inside codex.
//!
//! The server can also send **requests** (approvals, questions). Nobody can
//! answer them here, so each is refused at once, with a line in the output; an
//! unanswered one would hold the turn until its time limit. The one exception
//! is a call of a tool that agent-cli offered.
//!
//! ## Tools of agent-cli
//!
//! The tools named in `agent_tools` ([`Offer`]) go out as `dynamicTools` of
//! `thread/start`. Codex keeps the list with the thread and restores it on
//! `thread/resume`, which has no such field; so a changed list starts a new
//! thread with the whole conversation, as a changed system prompt does.
//!
//! Codex calls one with the request `item/tool/call`. If it belongs to the
//! running turn and names an offered tool, it becomes a
//! [`HostedCall`](crate::ai::ProviderEvent::HostedCall): the agent loop
//! decides, asks and runs, and the result is the answer to the request.
//! Meanwhile the link is read on, so notifications and further calls pass a call that waits, and the time limit
//! of the turn stands still. What is written goes through a queue that is
//! emptied next to the reading: neither side ever waits for the other to read
//! first.
//!
//! A call still open when the turn ends or is cancelled is withdrawn and
//! answered with an error; codex takes no harm from an answer that comes late.
//! `codex exec` has no way to offer a tool, so a list written out next to
//! `items` or `oneshot` is an error.
//!
//! `approvalPolicy` is sent as `never` when nothing is configured: that is what
//! `codex exec` runs with, while the app-server's own default is to ask.
//!
//! A cancelled turn (the stream is dropped) is stopped with `turn/interrupt`,
//! because codex would add the next `turn/start` to a turn that still runs.
//! The link is dropped, which ends the child, whenever its state is unknown:
//! after a time limit, a lost or corrupt stream, or an interrupt without an
//! end. Losing the child is survivable: threads live in rollout files on disk,
//! so a respawned server resumes them. A thread that is gone (`no rollout found
//! for thread id …` / `thread not found: …`) is dropped, and the next turn
//! starts a fresh one.
//!
//! ## The delegation rule
//!
//! Codex runs its own tools and keeps its own session. Its
//! `command_execution` items are **never** mapped to
//! [`ToolUse`](crate::ai::ProviderEvent::ToolUse); by the time an item
//! completes the command has already run inside codex, so converting it would
//! make the agent loop
//! execute the same command a second time. (Probed on this cycle's session: typed
//! `command_execution` `item.started`/`item.completed` with
//! `command`/`aggregated_output`/`exit_code`/`status`, on fresh *and* resume
//! legs.)
//!
//! ## Sandbox and trust settings
//!
//! Codex's default sandbox is **read-only**, which would block every command
//! delegation must run, so `sandbox` defaults to `workspace-write` here. How
//! the settings of `[provider.codex-cli]` reach codex:
//!
//! | setting | `codex exec` | app-server |
//! | --- | --- | --- |
//! | `sandbox` | `-s` | `sandbox` |
//! | `add_dir` | `--add-dir`, repeated | `runtimeWorkspaceRoots` |
//! | `approval_policy` | `-c approval_policy=…` | `approvalPolicy` |
//! | `bypass_sandbox_and_approvals` | `--dangerously-bypass-…` | `danger-full-access` and `never` |
//! | `skip_git_repo_check = true` (default) | `--skip-git-repo-check` | nothing: there is no such check |
//! | `skip_git_repo_check = false` | flag omitted | no counterpart |
//! | `extra_args` | verbatim | `-c`, `--enable`, `--disable`, `--strict-config` only |
//! | `session = "ephemeral"` | `--ephemeral` | `ephemeral:true` |
//! | `agent_tools` | no counterpart: an error unless empty | `dynamicTools` |
//!
//! A setting without a counterpart in the app-server selects `items` when no
//! wire is written in the config, with a notice; next to a written app-server it is an error.
//!
//! ## `codex exec` modes (`items`, `oneshot`)
//!
//! Every turn is one `codex exec --json` spawn with the prompt on stdin. A
//! fresh run emits `thread.started` (thread id), later turns spawn
//! `codex exec resume <thread_id> --json` (probe-verified geometry: exec-level
//! flags precede the `resume` subcommand, and the sandbox and model knobs
//! reach the resumed run). The transcript is never re-sent; codex holds the
//! history. `oneshot` delivers only the last agent message, once the run has
//! succeeded; it keeps no thread and sends the whole conversation every turn.
//!
//! ### Errors
//!
//! A turn fails on codex-side conditions (bad model, trust gate, bogus
//! resume id) with rc=1, empty stdout and the message on stderr, or
//! mid-stream as a `turn.failed` JSONL line. There is no "result" line on
//! the codex wire — a **normal** turn ends at stdout EOF with rc=0 — so EOF
//! with a nonzero exit is the error path and EOF with success simply ends
//! the turn (an error already delivered by `turn.failed` is never
//! duplicated: that line ends the stream). The resume-leg failure the probes
//! recorded — "no rollout found for thread id … (code -32600)" — names the
//! thread on stderr, so the provider treats exactly that signature as
//! *session lost* and clears its thread id: the next turn re-enters with a
//! fresh conversation (the recovery a lost or ephemeral thread needs), while
//! the surfaced error still tells the user what happened. A codex-side
//! failure that does not match the signature (bad model, trust gate) never
//! discards a perfectly good thread.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::ai::cli_child::{self, TurnClock};
use crate::ai::hosted::{known_at_start, transcript, Fingerprint, Offer, Program, SeenCalls};
use crate::ai::{
    join_system, join_user_since, Capabilities, EventStream, Message, Provider, ProviderContext,
    ToolSpec,
};
use crate::config::{Config, ConfigSource};
use crate::error::{AppError, Result};

use link::{spawn_app_server, AppServer, LinkGuard, LinkState, OPEN_TIMEOUT};
use rpc::RpcError;
use settings::{Settings, Transport};

mod exec;
mod link;
mod rpc;
mod settings;
mod spacing;
mod turn;

const DEFAULT_BIN: &str = "codex";
/// Bound on the stderr line channel. A chatty server can outpace the turn's
/// read pace, and an unbounded channel would grow without limit; with a hard
/// bound the drain never blocks on send (a momentarily-full channel drops the
/// newest line — only the tail is ever quoted in error messages).
const STDERR_CHANNEL_LINES: usize = 256;

/// The reading end of that channel.
type StderrRx = tokio::sync::mpsc::Receiver<String>;

/// Which turn shape the argv is built for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionAction {
    /// `codex exec` — a fresh conversation whose thread later turns resume.
    New,
    /// `codex exec resume <id>` — a later turn of the same thread.
    Resume(String),
    /// `codex exec --ephemeral` — sessionless (no resume exists or is wanted).
    None,
}

/// What varies per turn: the prompt text (stdin) and the session shape.
///
/// `delivered`/`system` ride the plan so the delivery watermark (`sent`) can
/// advance at the *commit* points (a turn actually accepted by codex), not at
/// planning time: a turn that fails before delivery (a dead link, a timeout
/// with the request undelivered, a session-lost resume) must not mark its
/// user turns as delivered — the next resume leg would silently skip them.
#[derive(Debug, Clone)]
pub(crate) struct TurnPlan {
    pub prompt: String,
    pub session: SessionAction,
    /// How many history entries this turn leaves codex holding once it is
    /// committed (`messages.len()` at plan time; unused when the plan fails).
    pub delivered: usize,
    /// The system text this turn's conversation was opened with (`None` when
    /// there is none); recorded at the same commit points. Planning a fresh
    /// leg re-reads it, so the value rides to the commit for symmetry with
    /// `delivered`.
    pub system: Option<String>,
    /// The tools a thread started by this turn is given (`None` when there are
    /// none); recorded with `system`.
    pub offered: Option<Fingerprint>,
}

/// The turn text for a leg where codex holds nothing yet: the persona/system
/// text (there is no system-prompt flag to carry it) followed by the whole
/// transcript, flattened.
pub(crate) fn fresh_prompt(messages: &[Message]) -> String {
    let (system, body) = transcript(messages);
    match system {
        Some(sys) if body.is_empty() => sys,
        Some(sys) => format!("{sys}\n\n{body}"),
        None => body,
    }
}

/// Resolve the configured executable: used as-is when it looks like a path,
/// otherwise searched on `PATH`.
pub(crate) fn resolve_bin(raw: &str) -> Result<PathBuf> {
    cli_child::resolve_bin(raw, "codex-cli", "Codex CLI", "Install the Codex CLI")
}

pub struct CodexCodeProvider {
    pub(crate) settings: Settings,
    context: ProviderContext,
    /// The thread id to `resume` after the first turn of a conversation.
    resume_id: Mutex<Option<String>>,
    /// History entries already delivered to codex (a fresh leg's flattened
    /// conversation or the turns a resume leg sent): only newer user turns go
    /// out again.
    sent: Mutex<usize>,
    /// The system text the current thread was opened with; a change forces a
    /// fresh conversation (the persona would otherwise be lost).
    current_system: Mutex<Option<String>>,
    /// The tools the current thread was started with; codex keeps them with
    /// it, also across children. A change forces a fresh conversation, too.
    offered: Mutex<Option<Fingerprint>>,
    /// What the user was told about the offered tools.
    told: std::sync::Mutex<HashSet<String>>,
    /// The resident `codex app-server` child (app-server mode, spawned lazily
    /// on the first turn). `None` also marks a dead link. A turn holds the
    /// lock to its end, and a cancelled one until codex has stopped it.
    server: Arc<Mutex<Option<AppServer>>>,
    /// Monotonic JSON-RPC request-id counter (allocate before sending a
    /// request; correlated replies carry the same `id`).
    rpc_seq: Arc<AtomicU64>,
}

impl CodexCodeProvider {
    pub fn from_config(cfg: &Config, source: &ConfigSource) -> Result<Self> {
        // An absent [provider.codex-cli] section is fine: every key has a
        // default, and the backend needs no credentials of its own (codex
        // carries its own authentication, as the claude-cli backend does).
        let entry = cfg.start.cli_entry(cfg.provider.codex_code.as_ref());
        let bin = resolve_bin(entry.bin.as_deref().unwrap_or(DEFAULT_BIN))?;
        let settings = Settings::from_entry(&entry, bin)?;
        for notice in &settings.notices {
            tracing::warn!("{notice}");
        }
        let provider = Self::new(settings, ProviderContext::new(source, None, None));
        provider.check_agent_tools(cfg);
        Ok(provider)
    }

    /// Tell at the start what can be told of `agent_tools` by then; see
    /// [`known_at_start`]. The first request tells the rest.
    fn check_agent_tools(&self, cfg: &Config) {
        let Some(names) = &self.settings.agent_tools else {
            return;
        };
        if !self.settings.offers_tools() {
            return;
        }
        let (names, tools) = known_at_start(names, cfg);
        self.select(Some(&names), &tools);
    }

    fn new(settings: Settings, context: ProviderContext) -> Self {
        Self {
            settings,
            context,
            resume_id: Mutex::new(None),
            sent: Mutex::new(0),
            current_system: Mutex::new(None),
            offered: Mutex::new(None),
            told: std::sync::Mutex::new(HashSet::new()),
            server: Arc::new(Mutex::new(None)),
            rpc_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    fn error(&self, stage: &str, detail: impl fmt::Display) -> String {
        format!(
            "{stage}\n  binary     : {}\n  transport  : {}\n  config     : {}\n  detail     : {detail}",
            self.settings.bin.display(),
            match self.settings.transport {
                Transport::Items => "items",
                Transport::OneShot => "oneshot",
                Transport::AppServer => "app-server",
            },
            self.context.config_path.display(),
        )
    }

    /// The way back to `codex exec`, for a codex whose app-server does not
    /// work with this program. It is the user's step: the mode never changes
    /// silently.
    fn with_way_back(&self, detail: impl fmt::Display) -> String {
        let also = if self.settings.app_server {
            " and remove app_server = true"
        } else {
            ""
        };
        format!(
            "{}\n  way back   : if this codex has no usable app-server, set \
             [provider.codex-cli] transport = \"items\"{also} to use `codex exec`",
            detail.to_string().trim_end()
        )
    }

    /// The message for a request that failed.
    fn rpc_error(&self, method: &str, e: &RpcError) -> String {
        let detail = e.describe(method);
        if e.unknown_method(method) {
            self.error(
                &format!("codex-cli: this codex does not know {method}"),
                self.with_way_back(detail),
            )
        } else if e.thread_lost() {
            self.error(
                &format!("codex-cli: {method} failed (session lost)"),
                detail,
            )
        } else {
            self.error(&format!("codex-cli: {method} failed"), detail)
        }
    }

    /// Drop the thread: the next turn re-enters fresh and re-flattens.
    async fn clear_thread(&self) {
        *self.resume_id.lock().await = None;
        *self.sent.lock().await = 0;
        *self.current_system.lock().await = None;
        *self.offered.lock().await = None;
    }

    /// The tools offered to codex in this request. A request without tools, as
    /// the one that condenses the history, offers nothing.
    fn offer(&self, tools: &[ToolSpec]) -> Offer {
        self.select(self.settings.agent_tools.as_deref(), tools)
    }

    /// Select `names` from `tools` and log what the user has to know about
    /// that, each thing once.
    fn select(&self, names: Option<&[String]>, tools: &[ToolSpec]) -> Offer {
        let (offer, notices) = Offer::select(Program::Codex, names, true, tools);
        let sandbox = offer.sandbox_notice(self.settings.sandbox_in_effect());
        let mut told = self.told.lock().unwrap_or_else(|e| e.into_inner());
        // The sandbox is one matter, whichever tools the notice lists.
        let all = notices
            .into_iter()
            .map(|n| (n.clone(), n))
            .chain(sandbox.map(|n| ("sandbox".to_string(), n)));
        for (key, notice) in all {
            if told.insert(key) {
                tracing::warn!("{notice}");
            }
        }
        offer
    }

    /// The prompt text for this turn, and how the session advances.
    ///
    /// A fresh persistent leg carries the whole transcript flat (with the
    /// system text prepended — codex is seeing this conversation for the
    /// first time) and records the thread it opens; a resume leg sends only
    /// the user turns codex has not seen; an ephemeral leg re-flattens every
    /// turn (each conversation stands alone). A change of the persona or of the
    /// offered tools re-enters fresh: a thread keeps what it was started with.
    /// So does a history compaction, whose request has a system text of its own
    /// and no tools; the request after it opens a thread with the whole
    /// conversation again.
    ///
    /// A resume leg without anything new means that the recorded state does
    /// not belong to this history: it re-enters fresh, too. An empty prompt is
    /// never sent.
    async fn plan_for_turn(
        &self,
        messages: &[Message],
        offered: Option<Fingerprint>,
    ) -> Result<TurnPlan> {
        let system = join_system(messages);
        if *self.current_system.lock().await != system || *self.offered.lock().await != offered {
            self.clear_thread().await;
        }
        let mut action = {
            let guard = self.resume_id.lock().await;
            self.settings.session_action(guard.as_deref())
        };
        let mut prompt = String::new();
        if matches!(action, SessionAction::Resume(_)) {
            prompt = join_user_since(messages, *self.sent.lock().await);
            if prompt.trim().is_empty() {
                self.clear_thread().await;
                action = self.settings.session_action(None);
            }
        }
        if !matches!(action, SessionAction::Resume(_)) {
            // Fresh and sessionless legs both carry the conversation flat:
            // codex holds nothing of it yet.
            prompt = fresh_prompt(messages);
        }
        if prompt.trim().is_empty() {
            return Err(AppError::provider(
                "codex-cli",
                "the conversation holds nothing to send",
            ));
        }
        // Not committed yet: the watermark and the system text advance only at
        // the turn's commit points (see `commit_delivery`), so a turn that
        // fails before its delivery is confirmed leaves the watermarks
        // untouched and the next resume leg re-sends everything undelivered.
        Ok(TurnPlan {
            prompt,
            session: action,
            delivered: messages.len(),
            system,
            offered,
        })
    }

    /// Advance the delivery watermarks after a committed turn: the history
    /// count, the system text and the tools this turn left codex holding. Called exactly
    /// where a turn's acceptance is established (`turn.rs`, `exec.rs`), never on a failed
    /// delivery.
    async fn commit_delivery(
        &self,
        delivered: usize,
        system: Option<String>,
        offered: Option<Fingerprint>,
    ) {
        *self.sent.lock().await = delivered;
        *self.current_system.lock().await = system;
        *self.offered.lock().await = offered;
    }

    /// One child per turn for the exec wires; the resident JSON-RPC child
    /// (`self.server`, spawned on first use) for the app-server.
    async fn turn(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<EventStream<'_>> {
        match self.settings.transport {
            Transport::Items | Transport::OneShot => self.exec_turn(messages).await,
            Transport::AppServer => self.app_server_turn(messages, tools).await,
        }
    }

    /// Spawn an app-server child and greet it with `initialize`. On failure
    /// the child is gone with the returned error. `experimental` asks for the
    /// part of the protocol that offering tools needs.
    async fn open_server(&self, experimental: bool) -> Result<AppServer> {
        let failed = |stage: &str, detail: String| {
            AppError::provider("codex-cli", self.error(stage, self.with_way_back(detail)))
        };
        let mut server = spawn_app_server(&self.settings, experimental)
            .await
            .map_err(|e| failed("the codex app-server could not be started", e.to_string()))?;
        let mut params = json!({ "clientInfo": {
            "name": "agent-cli",
            "version": env!("CARGO_PKG_VERSION"),
        }});
        if experimental {
            params["capabilities"] = json!({ "experimentalApi": true });
        }
        let deadline = Instant::now() + self.settings.turn_timeout.min(OPEN_TIMEOUT);
        // Nothing is asked before the first thread; what the server says now
        // concerns no turn.
        let mut inbox = VecDeque::new();
        server
            .call(&self.rpc_seq, &mut inbox, "initialize", params, deadline)
            .await
            .map_err(|e| {
                failed(
                    "the codex app-server could not be started",
                    e.describe("initialize"),
                )
            })?;
        // A failure shows at the next request, which can start a new child.
        let initialized = json!({ "jsonrpc": "2.0", "method": "initialized" });
        server.send(&initialized.to_string());
        Ok(server)
    }

    /// Take the link for one turn. A child that exited since the last one is
    /// replaced: its threads live in rollout files on disk, so the new one
    /// resumes them. So is one that was started without `experimental` when it
    /// is needed.
    async fn open_link(&self, experimental: bool) -> Result<(LinkGuard, bool)> {
        let mut slot = self.server.clone().lock_owned().await;
        if let Some(server) = slot.as_mut() {
            let exited = matches!(server.child.try_wait(), Ok(Some(_)));
            if exited || (experimental && !server.experimental) {
                *slot = None;
            } else {
                // What it said before this turn explains nothing in it, and a
                // full channel would drop the lines that do.
                let _ = server.stderr_now();
            }
        }
        let resident = slot.is_some();
        if !resident {
            *slot = Some(self.open_server(experimental).await?);
        }
        let link = LinkGuard {
            slot: Some(slot),
            seq: self.rpc_seq.clone(),
            inbox: VecDeque::new(),
            state: LinkState::Idle,
            clock: TurnClock::start(self.settings.turn_timeout),
            calls: Vec::new(),
            seen: SeenCalls::default(),
        };
        Ok((link, resident))
    }

    async fn record_thread(&self, tid: &str) {
        self.resume_id.lock().await.replace(tid.to_string());
    }
}

#[async_trait]
impl Provider for CodexCodeProvider {
    fn name(&self) -> &str {
        "codex-cli"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            // Token-grain deltas on the app-server, whole items on `items`;
            // one-shot delivers the reply once at the end.
            streaming: self.settings.transport != Transport::OneShot,
            // Read by the start banner only, where it tells the user whether
            // tools of agent-cli can be called. Codex runs its own ones in any
            // case, and none of them is ever a `ToolUse`.
            tool_use: self.settings.offers_tools(),
            thinking: false,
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
        // `codex exec` takes no tool definitions, so only the app-server uses
        // `tools`.
        self.turn(messages, tools).await
    }

    async fn reset_conversation(&self) {
        // The lock waits for a cancelled turn to end, so nothing of it can
        // record a thread afterwards.
        *self.server.lock().await = None;
        self.clear_thread().await;
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ai/codex_code.rs"]
mod tests;
