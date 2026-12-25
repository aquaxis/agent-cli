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
//! [`ProviderEvent::HostedCall`]: the agent loop decides, asks and runs, and
//! the result is the answer to the request. Meanwhile the link is read on, so
//! notifications and further calls pass a call that waits, and the time limit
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
//! [`ProviderEvent::ToolUse`]; by the time an item completes the command has
//! already run inside codex, so converting it would make the agent loop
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
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use serde_json::{json, Value};
use tokio::io::Lines;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{oneshot, Mutex, OwnedMutexGuard};
use tokio::time::Instant;

use crate::ai::cli_child;
use crate::ai::hosted::{
    codex_result, known_at_start, transcript, Fingerprint, Offer, Program, SeenCalls, ToolRequest,
    REPEATED,
};
use crate::ai::{
    join_system, join_user_since, Capabilities, EventStream, HostedResult, Message, Provider,
    ProviderContext, ProviderEvent, ToolSpec,
};
use crate::config::{Config, ConfigSource, ProviderEntry};
use crate::error::{AppError, Result};

const DEFAULT_BIN: &str = "codex";
const DEFAULT_TURN_TIMEOUT_SECS: u64 = 900;
/// Delegation must run commands; codex's own default is read-only, which
/// would block every tool it tries to run for the agent.
const DEFAULT_SANDBOX: &str = "workspace-write";
/// Limit for starting the app-server up to its `initialize` answer. It is a
/// local program that asks nobody, and a cancellation cannot end this wait.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a cancelled turn may take to end in codex before the link is
/// dropped. The next turn waits for it.
const INTERRUPT_GRACE: Duration = Duration::from_secs(5);
/// How long the output of a child that takes no more input is still read. What
/// it said before it went is worth more than the write error.
const BROKEN_PIPE_GRACE: Duration = Duration::from_millis(500);
/// Lines of the child's stderr retained for error messages.
const STDERR_TAIL_LINES: usize = 20;
/// Bound on the stderr line channel. A chatty server can outpace the turn's
/// read pace, and an unbounded channel would grow without limit; with a hard
/// bound the drain never blocks on send (a momentarily-full channel drops the
/// newest line — only the tail is ever quoted in error messages).
const STDERR_CHANNEL_LINES: usize = 256;

/// Bounded stderr line channel end types (`try_send`-fed drain, tail-keeping
/// consumers). Dropping lines on overflow is fine: only the tail is quoted.
type StderrTx = tokio::sync::mpsc::Sender<String>;
type StderrRx = tokio::sync::mpsc::Receiver<String>;

/// The wire, and with it the output granularity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transport {
    /// `codex exec --json`: items as they arrive (turn-grain, not
    /// token-grain); the prompt is text on stdin.
    Items,
    /// The same run, delivering only its last agent message, once at the end.
    OneShot,
    /// One resident `codex app-server --listen stdio://` child, newline-
    /// delimited JSON-RPC 2.0 in both directions. The default.
    AppServer,
}

/// Whether codex's session persists between turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionMode {
    /// `codex exec resume <thread_id>` from the second turn on.
    Persistent,
    /// `--ephemeral`: each conversation stands alone.
    Ephemeral,
}

/// Resolved, validated configuration.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub bin: PathBuf,
    pub model: Option<String>,
    pub transport: Transport,
    pub session: SessionMode,
    pub sandbox: String,
    pub add_dir: Vec<String>,
    pub approval_policy: Option<String>,
    pub bypass_sandbox_and_approvals: bool,
    pub skip_git_repo_check: bool,
    pub turn_timeout: Duration,
    pub extra_args: Vec<String>,
    /// `app_server = true` was written. The wire itself is `transport`; this
    /// only tells a message which key the user has to change.
    pub app_server: bool,
    /// The tools of agent-cli codex may call, as written; `None` is the default
    /// list. Never a non-empty list next to an exec transport.
    pub agent_tools: Option<Vec<String>>,
    /// What the user has to know about how the settings were read. Logged once
    /// when the provider is built.
    pub notices: Vec<String>,
}

/// The first of `args` that `codex app-server` does not take, if any. It
/// accepts the configuration flags only, not the options of `codex exec`.
fn first_exec_only_arg(args: &[String]) -> Option<&str> {
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let takes_value = match arg.as_str() {
            "--strict-config" => false,
            "-c" | "--config" | "--enable" | "--disable" => true,
            other => {
                let inline = ["--config=", "--enable=", "--disable="];
                if inline.iter().any(|flag| other.starts_with(flag)) {
                    false
                } else {
                    return Some(arg);
                }
            }
        };
        if takes_value && rest.next().is_none() {
            return Some(arg);
        }
    }
    None
}

/// Whether `extra_args` sets the approval policy itself (`-c
/// approval_policy=…`). A request parameter would override that silently.
fn args_set_approval_policy(args: &[String]) -> bool {
    args.iter().any(|arg| {
        let pair = arg.strip_prefix("--config=").unwrap_or(arg);
        pair.split_once('=')
            .is_some_and(|(key, _)| key.trim() == "approval_policy")
    })
}

/// `approval_policy` as the app-server takes it. The value is read as
/// `codex -c approval_policy=…` reads it: as TOML, or else as plain text.
/// `on-failure`, which the protocol no longer has, becomes `on-request`, as
/// codex itself reads it from a config file.
fn approval_param(raw: &str) -> Value {
    let raw = raw.trim();
    let value = toml::from_str::<toml::Table>(&format!("v = {raw}"))
        .ok()
        .and_then(|mut table| table.remove("v"))
        .and_then(|v| serde_json::to_value(v).ok())
        .unwrap_or_else(|| json!(raw));
    if value == json!("on-failure") {
        json!("on-request")
    } else {
        value
    }
}

impl Settings {
    fn from_entry(entry: &ProviderEntry, bin: PathBuf) -> Result<Self> {
        let app_server = entry.app_server.unwrap_or(false);
        let written = entry
            .transport
            .as_deref()
            .map(|raw| {
                cli_child::parse_enum(
                    "codex-cli",
                    "transport",
                    Some(raw),
                    &[
                        ("items", Transport::Items),
                        ("oneshot", Transport::OneShot),
                        ("app-server", Transport::AppServer),
                    ],
                    Transport::AppServer,
                )
            })
            .transpose()?;
        let extra_args = entry.extra_args.clone().unwrap_or_default();

        // Settings only `codex exec` can carry out. None is dropped silently:
        // it would change what codex may do without a word.
        let mut exec_only = Vec::new();
        if entry.skip_git_repo_check == Some(false) {
            exec_only.push("skip_git_repo_check = false".to_string());
        }
        if let Some(arg) = first_exec_only_arg(&extra_args) {
            exec_only.push(format!("extra_args (\"{arg}\")"));
        }

        let mut notices = Vec::new();
        let transport = match (written, app_server) {
            (Some(Transport::Items | Transport::OneShot), true) => {
                return Err(AppError::provider(
                    "codex-cli",
                    format!(
                        "[provider.codex-cli] transport = \"{}\" conflicts with \
                         app_server = true, which means transport = \"app-server\".\n  \
                         Remove one of the two.",
                        entry.transport.as_deref().unwrap_or_default().trim()
                    ),
                ));
            }
            (Some(Transport::AppServer), _) | (None, true) => {
                if !exec_only.is_empty() {
                    return Err(AppError::provider(
                        "codex-cli",
                        format!(
                            "[provider.codex-cli] the app-server wire (transport = \"app-server\" \
                             or app_server = true) conflicts with: {}.\n  \
                             The app-server has no counterpart for it; of extra_args it takes \
                             -c/--config, --enable, --disable and --strict-config.\n  \
                             Remove that setting, or use transport = \"items\" without \
                             app_server = true.",
                            exec_only.join(", ")
                        ),
                    ));
                }
                Transport::AppServer
            }
            (Some(other), false) => other,
            // `app_server = false` written out is a choice, not a default.
            (None, false) if entry.app_server.is_some() => Transport::Items,
            (None, false) if !exec_only.is_empty() => {
                notices.push(format!(
                    "[provider.codex-cli] using transport = \"items\" (codex exec, prompt sent as \
                     text): the JSON app-server has no counterpart for {}. Write transport = \
                     \"items\" to keep this without the notice, or remove the setting.",
                    exec_only.join(", ")
                ));
                Transport::Items
            }
            (None, false) => Transport::AppServer,
        };
        if transport != Transport::AppServer
            && entry.agent_tools.as_ref().is_some_and(|t| !t.is_empty())
        {
            // The wire may have been chosen by another setting, so the message
            // says what to change about that, too.
            let name = if transport == Transport::OneShot {
                "oneshot"
            } else {
                "items"
            };
            let (why, remedy) = if written.is_some() {
                (String::new(), "use transport = \"app-server\"".to_string())
            } else if entry.app_server.is_some() {
                (
                    " (chosen by app_server = false)".to_string(),
                    "remove app_server = false".to_string(),
                )
            } else {
                let cause = exec_only.join(", ");
                (
                    format!(" (chosen because of {cause})"),
                    format!("remove {cause}"),
                )
            };
            return Err(AppError::provider(
                "codex-cli",
                format!(
                    "[provider.codex-cli] agent_tools conflicts with transport = \"{name}\"{why}: \
                     `codex exec` cannot call the tools of agent-cli.\n  \
                     Remove agent_tools or set it to [], or {remedy}."
                ),
            ));
        }
        let bypass = entry.bypass_sandbox_and_approvals.unwrap_or(false);
        if transport == Transport::AppServer
            && !bypass
            && entry
                .approval_policy
                .as_deref()
                .is_some_and(|p| p.trim().trim_matches(['"', '\'']) == "on-failure")
        {
            notices.push(
                "[provider.codex-cli] approval_policy = \"on-failure\" is sent as \"on-request\": \
                 the codex app-server does not know it any more."
                    .to_string(),
            );
        }

        Ok(Self {
            bin,
            model: entry.model.clone(),
            transport,
            session: cli_child::parse_enum(
                "codex-cli",
                "session",
                entry.session.as_deref(),
                &[
                    ("persistent", SessionMode::Persistent),
                    ("ephemeral", SessionMode::Ephemeral),
                ],
                SessionMode::Persistent,
            )?,
            sandbox: entry
                .sandbox
                .clone()
                .unwrap_or_else(|| DEFAULT_SANDBOX.to_string()),
            add_dir: entry.add_dir.clone().unwrap_or_default(),
            approval_policy: entry.approval_policy.clone(),
            bypass_sandbox_and_approvals: bypass,
            // Default true, probe-backed: agent-cli runs codex from its own
            // possibly-untrusted working directory, and delegation is exactly
            // the shape that must not ask before each tool (the claude-cli
            // delegation path behaves the same way).
            skip_git_repo_check: entry.skip_git_repo_check.unwrap_or(true),
            turn_timeout: Duration::from_secs(
                entry.turn_timeout_secs.unwrap_or(DEFAULT_TURN_TIMEOUT_SECS),
            ),
            extra_args,
            app_server,
            agent_tools: entry.agent_tools.clone(),
            notices,
        })
    }

    /// Whether codex can be offered tools of agent-cli at all.
    fn offers_tools(&self) -> bool {
        self.transport == Transport::AppServer
            && self.agent_tools.as_ref().is_none_or(|t| !t.is_empty())
    }

    /// The sandbox in effect.
    fn sandbox_in_effect(&self) -> &str {
        if self.bypass_sandbox_and_approvals {
            "danger-full-access"
        } else {
            &self.sandbox
        }
    }

    /// True when delegation persists its codex-side session across turns.
    fn persistent(&self) -> bool {
        self.session == SessionMode::Persistent
    }

    /// Which turn shape the argv is built for, given the recorded thread.
    fn session_action(&self, resume: Option<&str>) -> SessionAction {
        match (self.persistent(), resume) {
            (true, Some(id)) => SessionAction::Resume(id.to_string()),
            (true, None) => SessionAction::New,
            (false, _) => SessionAction::None,
        }
    }
}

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

/// Build the argument vector of a `codex exec` turn. Pure: no I/O, so the flag
/// set of every session combination is unit-testable, mirroring claude-cli's
/// `build_args`. Both exec transports run the same command; they differ only
/// in when the reply is delivered.
///
/// Flag order is fixed (and asserted by tests) so that changes are visible in
/// diffs, and follows the probe-verified geometry: exec-level flags come
/// first — the `resume` subcommand must come **after** them, because
/// `codex exec resume [OPTIONS] [SESSION_ID] [PROMPT]` rejects exec-level
/// flags placed past it (observed live: `resume tid --json …` fails with
/// "unexpected argument '-s' found", while flags placed on `exec` before the
/// subcommand reach the resumed run). Session shape, `extra_args`, then the
/// stdin marker `-`.
pub(crate) fn build_args(s: &Settings, plan: &TurnPlan) -> Vec<String> {
    let mut a: Vec<String> = vec!["--json".into()];

    a.push("-s".into());
    a.push(s.sandbox.clone());
    for dir in &s.add_dir {
        a.push("--add-dir".into());
        a.push(dir.clone());
    }
    if let Some(policy) = &s.approval_policy {
        a.push("-c".into());
        a.push(format!("approval_policy={policy}"));
    }
    if s.bypass_sandbox_and_approvals {
        a.push("--dangerously-bypass-approvals-and-sandbox".into());
    }
    if let Some(model) = &s.model {
        a.push("-m".into());
        a.push(model.clone());
    }
    if s.skip_git_repo_check {
        a.push("--skip-git-repo-check".into());
    }
    if plan.session == SessionAction::None {
        a.push("--ephemeral".into());
    }
    a.extend(s.extra_args.iter().cloned());

    if let SessionAction::Resume(id) = &plan.session {
        a.push("resume".into());
        a.push(id.clone());
    }

    // The prompt rides stdin (`-`), keeping user text out of argv and out of
    // process listings.
    a.push("-".into());
    a
}

/// Parser state across one turn's JSONL lines.
#[derive(Default)]
pub(crate) struct LineState {
    thread: Option<String>,
}

pub(crate) struct LineOutcome {
    pub events: Vec<ProviderEvent>,
    pub turn_done: bool,
}

impl LineOutcome {
    fn empty() -> Self {
        Self {
            events: Vec::new(),
            turn_done: false,
        }
    }
}

/// Map one stdout line of `codex exec --json` to agent-cli events.
///
/// `thread.started` is pinned into the state (the caller carries it to
/// `codex exec resume` on the next turn) and never surfaced to the REPL.
/// Unknown line types (`turn.started`, `turn.completed`, item types a later
/// release adds) and unparsable lines are ignored — the wire shapes are the
/// CLI's implementation detail, as in the claude-cli parser.
pub(crate) fn map_line(line: &str, st: &mut LineState) -> LineOutcome {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return LineOutcome::empty();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(v) => map_value(&v, st),
        Err(e) => {
            // A stray non-JSON line (a warning, a banner) must not kill a turn.
            tracing::debug!(target: "agent_cli::ai::codex_code", error = %e, line = %trimmed, "unparsable line ignored");
            LineOutcome::empty()
        }
    }
}

pub(crate) fn map_value(v: &Value, st: &mut LineState) -> LineOutcome {
    let mut events = Vec::new();
    match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
        // Pin the thread id the moment it appears; the session resumes from
        // it on the next turn. Never surfaced to the REPL.
        "thread.started" => {
            if let Some(id) = v.get("thread_id").and_then(|t| t.as_str()) {
                st.thread = Some(id.to_string());
            }
        }
        "item.completed" => {
            let item = v.get("item").cloned().unwrap_or(Value::Null);
            match item.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                // NEVER converted to ProviderEvent::ToolUse: codex has already
                // executed it, so handing it to the agent loop would run the
                // same command a second time.
                "command_execution" => {
                    tracing::debug!(
                        target: "agent_cli::ai::codex_code",
                        command = item.get("command").and_then(|c| c.as_str()).unwrap_or(""),
                        exit_code = item.get("exit_code").and_then(|c| c.as_i64()).unwrap_or(-1),
                        "tool executed by codex"
                    );
                }
                "agent_message" => {
                    if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                        if !text.is_empty() {
                            events.push(ProviderEvent::Text {
                                delta: text.to_string(),
                            });
                        }
                    }
                }
                "error" => {
                    let msg = item
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("codex reported an error")
                        .to_string();
                    events.push(ProviderEvent::Error { message: msg });
                }
                // Other item types (reasoning, file changes, …) and any type a
                // later CLI release adds: ignored, as claude-cli tolerates
                // unknown line types.
                _ => {}
            }
        }
        // A mid-turn failure (a bad model name, for instance). `turn.failed`
        // ends the turn; the child then exits nonzero, and EOF is handled by
        // the turn driver.
        "turn.failed" => {
            let msg = v
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("codex turn failed");
            events.push(ProviderEvent::Error {
                message: msg.to_string(),
            });
            events.push(ProviderEvent::Done);
            return LineOutcome {
                events,
                turn_done: true,
            };
        }
        // turn.started / turn.completed / anything a later release adds.
        _ => {}
    }
    LineOutcome {
        events,
        turn_done: false,
    }
}

/// The output of one turn, as far as its line ends matter: codex can send
/// several messages in a turn, and shown one after the other they would run
/// together. The text of a message is passed on as it is.
struct Spacing {
    /// The message the last text belonged to.
    item: Option<String>,
    /// A blank line is due before the next text that is more than line feeds.
    due: bool,
    /// Line feeds the output ends with; the beginning counts as a line's start.
    feeds: usize,
}

impl Spacing {
    fn new() -> Self {
        Self {
            item: None,
            due: false,
            feeds: 1,
        }
    }

    /// Text of the message `item`, with what is missing of the blank line that
    /// separates it from the message before.
    fn text(&mut self, item: &str, delta: String) -> String {
        if delta.is_empty() {
            return delta;
        }
        if self.item.as_deref() != Some(item) {
            self.due = self.item.is_some();
            self.item = Some(item.to_string());
        }
        let leading = delta.len() - delta.trim_start_matches('\n').len();
        if leading == delta.len() {
            self.feeds += leading;
            return delta;
        }
        let missing = if std::mem::take(&mut self.due) {
            2usize.saturating_sub(self.feeds + leading)
        } else {
            0
        };
        self.feeds = delta.len() - delta.trim_end_matches('\n').len();
        if missing == 0 {
            delta
        } else {
            format!("{}{delta}", "\n".repeat(missing))
        }
    }

    /// A line of agent-cli's own, on a line of its own.
    fn line(&mut self, line: &str) -> String {
        let lead = if self.feeds == 0 { "\n" } else { "" };
        self.feeds = 1;
        format!("{lead}{line}\n")
    }
}

/// The stderr signature of a resume leg whose thread no longer exists
/// (probed: rc=1, empty stdout,
/// `Error: thread/resume: ... no rollout found for thread id ... (code -32600)`).
pub(crate) fn is_resume_not_found(stderr: &str) -> bool {
    stderr.contains("no rollout found for thread id")
}

/// The app-server's words for a thread it does not have: the first on
/// `thread/resume`, the second on `turn/start`.
fn is_thread_lost(message: &str) -> bool {
    is_resume_not_found(message) || message.contains("thread not found")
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

/// The child's piped ends, plus a background drain of stderr. Every stderr
/// line is forwarded over a channel, so the turn's end can await the drain's
/// completion (stderr EOF) before quoting the tail — `wait()` alone races
/// with the reader, which can still be mid-line when the child's exit status
/// is already known.
struct ChildParts {
    child: Child,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr_tail: StderrRx,
}

/// Spawn one `codex exec` turn: write the prompt to stdin and close the pipe
/// (`-` reads to EOF — a pipe held open would keep the run waiting for a
/// prompt that never completes, as observed on the probed CLI).
async fn spawn(settings: &Settings, args: &[String], prompt: &str) -> Result<ChildParts> {
    let mut cmd = Command::new(&settings.bin);
    cmd.arg("exec")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Guarantees no orphan survives agent-cli exiting or the provider
        // being dropped mid-turn.
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| {
        AppError::provider(
            "codex-cli",
            format!("failed to spawn {}: {e}", settings.bin.display()),
        )
    })?;
    {
        let mut stdin: ChildStdin = child.stdin.take().ok_or_else(|| {
            AppError::provider("codex-cli", "child stdin unavailable".to_string())
        })?;
        // A BrokenPipe on the prompt write is not a failure of this turn: it
        // means the child stopped reading before the prompt was complete —
        // which is exactly what codex does when it refuses a run before
        // reading its input (the trust gate, a bad flag) or when the process
        // exits early. The turn's own outcome is carried by the exit status
        // and the stderr tail, which the EOF path reads; failing the turn
        // here instead would surface "broken pipe" and hide the real reason.
        match stdin.write_all(prompt.as_bytes()).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                tracing::debug!(target: "agent_cli::ai::codex_code", "child closed stdin before the prompt finished: deferring to its exit status");
            }
            Err(e) => {
                return Err(AppError::provider(
                    "codex-cli",
                    format!("failed to send the prompt: {e}"),
                ));
            }
        }
        // Close: the prompt is complete. Same BrokenPipe tolerance — the pipe
        // closing under us is the child exiting, not a failed send.
        if let Err(e) = stdin.shutdown().await {
            if e.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(AppError::provider(
                    "codex-cli",
                    format!("failed to close the prompt pipe: {e}"),
                ));
            }
        }
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::provider("codex-cli", "child stdout unavailable"))?;
    // Drained continuously: an undrained pipe would block the child once the
    // buffer fills, and the tail is what error messages quote. The channel is
    // bounded, so a chatty child cannot grow the queue without limit; a
    // momentarily-full channel drops the newest line (only the tail is ever
    // quoted, and a full channel means the reader is already behind).
    let (stderr_tx, stderr_tail): (StderrTx, StderrRx) =
        tokio::sync::mpsc::channel(STDERR_CHANNEL_LINES);
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                // try_send never blocks the drain; Closed means the receiver
                // is gone and nobody will read further lines.
                if let Err(e) = stderr_tx.try_send(line) {
                    // Full ⇒ drop the newest line (only the tail is quoted
                    // and the reader is already behind); Closed ⇒ the
                    // receiver is gone and nobody will read further lines.
                    if matches!(e, tokio::sync::mpsc::error::TrySendError::Closed(_)) {
                        break;
                    }
                }
            }
        });
    }
    Ok(ChildParts {
        child,
        stdout: BufReader::new(stdout).lines(),
        stderr_tail,
    })
}

/// Consume the stderr channel to EOF: the caller reads this only after the
/// child has exited, so the pipe (already closing) drains promptly. The last
/// `STDERR_TAIL_LINES` lines are kept — errors quote the tail, not the whole
/// stream.
async fn stderr_text(tail: &mut StderrRx) -> String {
    use std::collections::VecDeque;
    let mut lines = VecDeque::new();
    while let Some(line) = tail.recv().await {
        if lines.len() == STDERR_TAIL_LINES {
            lines.pop_front();
        }
        lines.push_back(line);
    }
    lines.into_iter().collect::<Vec<_>>().join("\n")
}

/// One resident `codex app-server --listen stdio://` child: a link that
/// survives across turns (its thread ids live in rollout files on disk, so a
/// respawned link resumes where it left off — probed cross-process). The turn
/// driver holds the provider's `server` mutex for the whole turn, so the link
/// is strictly single-flight: one request waits for its answer at a time.
struct AppServer {
    child: Child,
    /// Newline-delimited JSON-RPC 2.0 from the server.
    stdout: Lines<BufReader<ChildStdout>>,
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
    experimental: bool,
    /// Lines of the child's stderr kept for error messages (drained by a
    /// dedicated task; an undrained pipe would block the child).
    stderr_tail: StderrRx,
}

impl AppServer {
    /// The stderr text after stdout ended or a write failed. The child is
    /// exiting, so its last words are waited for, but not for ever: a process
    /// it started can hold the pipe open.
    async fn stderr_at_exit(&mut self) -> String {
        let mut lines = VecDeque::new();
        let drain = async {
            while let Some(line) = self.stderr_tail.recv().await {
                if lines.len() == STDERR_TAIL_LINES {
                    lines.pop_front();
                }
                lines.push_back(line);
            }
        };
        let _ = tokio::time::timeout(Duration::from_millis(500), drain).await;
        lines.into_iter().collect::<Vec<_>>().join("\n")
    }

    /// The stderr text available right now (non-blocking snapshot of the
    /// tail buffer, used in error paths without awaiting the drain).
    fn stderr_now(&mut self) -> String {
        let mut lines = VecDeque::new();
        while let Ok(line) = self.stderr_tail.try_recv() {
            if lines.len() == STDERR_TAIL_LINES {
                lines.pop_front();
            }
            lines.push_back(line);
        }
        lines.into_iter().collect::<Vec<_>>().join("\n")
    }
}

impl Drop for AppServer {
    /// agent-cli never lets an orphan survive: dropping the provider (or the
    /// link) kills the resident child. `kill_on_drop` is belt and braces.
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// One message from the server, as its members say: a request carries `method`
/// and `id`, a notification only `method`, an answer only `id`.
enum RpcMessage {
    Notice(Option<MethodName>, Value),
    /// The server asks something and waits for an answer with the same id. Its
    /// ids are a numbering of their own, unrelated to ours.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// An answer to one of our requests: its id and its `result`/`error` pair.
    Answer(Value, AnswerPair),
    Malformed,
}

/// A JSON-RPC answer's `result`/`error` pair (`None` = absent). Protocol-wise
/// exactly one is present; the driver treats "neither" as a protocol breach.
type AnswerPair = (Option<Value>, Option<JsonRpcError>);

/// A JSON-RPC error object (`{"code":-32600,"message":"..."}`; `data` is an
/// optional extra).
struct JsonRpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl JsonRpcError {
    /// Parse an `error` member; `null`/missing shape is an unknown failure.
    fn parse(v: &Value) -> Option<Self> {
        let code = v.get("code")?.as_i64()?;
        let message = v.get("message").and_then(|m| m.as_str())?.to_string();
        Some(Self {
            code,
            message,
            data: v.get("data").cloned(),
        })
    }

    fn display(&self) -> String {
        match &self.data {
            Some(d) => format!("{} (code {}): {}", self.message, self.code, d),
            None => format!("{} (code {})", self.message, self.code),
        }
    }
}

/// The notifications the driver uses; every other name is ignored (the server
/// may add methods, and a `warning` never fails a turn).
fn class_of(method: &str) -> Option<MethodName> {
    match method {
        "item/agentMessage/delta" => Some(MethodName::AgentDelta),
        "item/completed" => Some(MethodName::ItemCompleted),
        "turn/completed" => Some(MethodName::TurnCompleted),
        "error" => Some(MethodName::Error),
        "serverRequest/resolved" => Some(MethodName::RequestResolved),
        _ => None,
    }
}

/// The classified method name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MethodName {
    /// `item/agentMessage/delta`: `params.delta` is token-grain reply text.
    AgentDelta,
    /// `params.requestId` names a request of the server that is settled: it was
    /// answered, or codex wants no answer any more.
    RequestResolved,
    /// An item is complete (typed item object).
    ItemCompleted,
    /// A turn reached its end: `params.turn.status` is `completed`,
    /// `interrupted` or `failed`.
    TurnCompleted,
    /// `params.error.message`, with `willRetry` telling whether codex goes on.
    /// It never ends the turn: `turn/completed` follows.
    Error,
}

/// Read one link line from the child's stdout into a message class. A line
/// that is not JSON or not a JSON-RPC object is malformed: diagnostics go to
/// stderr, so on stdout it means the stream is corrupt.
async fn read_message(out: &mut Lines<BufReader<ChildStdout>>) -> Option<RpcMessage> {
    let line = match out.next_line().await {
        Ok(Some(line)) => line,
        _ => return None, // EOF: the link is gone.
    };
    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
        return Some(RpcMessage::Malformed);
    };
    let id = v.get("id").filter(|id| !id.is_null());
    if let Some(method) = v.get("method").and_then(|m| m.as_str()) {
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        return Some(match id {
            Some(id) => RpcMessage::Request {
                id: id.clone(),
                method: method.to_string(),
                params,
            },
            None => RpcMessage::Notice(class_of(method), params),
        });
    }
    if let Some(id) = id {
        let err = v.get("error").and_then(JsonRpcError::parse);
        let result = v.get("result").cloned();
        return Some(RpcMessage::Answer(id.clone(), (result, err)));
    }
    Some(RpcMessage::Malformed)
}

/// Build one JSON-RPC 2.0 request line.
fn request(id: u64, method: &str, params: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
}

/// Why a request on the link brought no usable answer.
enum RpcError {
    /// The request could not be written: the child is gone. The text is the
    /// I/O error and what the child said on stderr.
    Write(String),
    TimedOut(String),
    /// stdout reached its end; the text is the child's stderr.
    Lost(String),
    Malformed(String),
    /// An answer to a request that is not waiting for one.
    OutOfOrder(Value, u64),
    /// An answer with neither or both of `result` and `error`.
    NotAResponse,
    /// The server answered with an error. The only case after which the state
    /// of the link is known, so the only one that keeps it.
    Refused(JsonRpcError),
}

impl RpcError {
    fn describe(&self, method: &str) -> String {
        match self {
            Self::Write(e) => format!("app-server write failed: {e}"),
            Self::TimedOut(tail) => {
                format!("app-server link timed out waiting for {method}. {tail}")
            }
            Self::Lost(tail) => {
                format!("app-server link lost (stdout EOF) while waiting for {method}. {tail}")
            }
            Self::Malformed(tail) => {
                format!(
                    "app-server link sent an unparsable line while waiting for {method}. {tail}"
                )
            }
            Self::OutOfOrder(got, want) => format!(
                "app-server replied to id {got} while waiting for id {want} ({method}) — \
                 out-of-order answer"
            ),
            Self::NotAResponse => format!("{method} answer is not a JSON-RPC response"),
            Self::Refused(e) => format!("{method} failed: {}", e.display()),
        }
    }

    /// The server is of a version that does not have `method`. It says so with
    /// the code of any invalid request, so the text decides; the method's name
    /// is part of it, because a bad value of a parameter reads alike.
    fn unknown_method(&self, method: &str) -> bool {
        match self {
            Self::Refused(e) => {
                e.code == -32601 || e.message.contains(&format!("unknown variant `{method}`"))
            }
            _ => false,
        }
    }

    /// The child was gone before it took the request.
    fn link_was_dead(&self) -> bool {
        matches!(self, Self::Write(_) | Self::Lost(_))
    }

    fn thread_lost(&self) -> bool {
        matches!(self, Self::Refused(e) if is_thread_lost(&e.message))
    }
}

/// What reached the turn from the link.
enum Incoming {
    Notice(MethodName, Value),
    /// The server asked something and got a refusal; the line to show.
    Refused(String),
    /// `item/tool/call`: the id and the params. Not answered yet, because it
    /// takes the running turn to judge it.
    Call(Value, Value),
}

/// The request by which codex calls a tool of agent-cli.
const TOOL_CALL: &str = "item/tool/call";

/// What a call is answered that has no result, because nobody took it or it
/// was given up.
const NO_RESULT: &str = "no result: agent-cli did not run the call or gave it up halfway";
/// The same for a call the end of its turn cut off.
const TURN_OVER: &str = "no result: the turn is over";

/// The answer to a call that is refused outright.
fn refused_call() -> Value {
    json!({ "contentItems": [], "success": false })
}

/// The answer line for a request of the server.
fn answer_line(id: &Value, result: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}

/// The answer to a request from the server, and what to tell the user.
///
/// Every known request is refused in its own form: approvals are not asked
/// for by agent-cli (`approvalPolicy` is `never` unless configured), and there
/// is nobody to answer a question. A request unknown here gets a JSON-RPC
/// error, never silence, because the turn would wait for the answer.
fn refusal(method: &str, params: &Value) -> (std::result::Result<Value, Value>, String) {
    let field = |key: &str| {
        params.get(key).and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Array(words) => Some(
                words
                    .iter()
                    .filter_map(|w| w.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => None,
        })
    };
    let (answer, what) = match method {
        "item/commandExecution/requestApproval" => (
            json!({ "decision": "decline" }),
            ("approval of a command", field("command")),
        ),
        "item/fileChange/requestApproval" => (
            json!({ "decision": "decline" }),
            ("approval of a file change", field("reason")),
        ),
        "item/permissions/requestApproval" => (
            json!({ "permissions": {}, "scope": "turn" }),
            ("more permissions", field("reason")),
        ),
        "item/tool/requestUserInput" => {
            (json!({ "answers": {} }), ("an answer from the user", None))
        }
        "mcpServer/elicitation/request" => (
            json!({ "action": "decline", "content": null, "_meta": null }),
            ("an answer for an MCP server", field("message")),
        ),
        TOOL_CALL => (refused_call(), ("a tool of agent-cli", field("tool"))),
        "execCommandApproval" | "applyPatchApproval" => (
            json!({ "decision": { "denied": { "rejection": "agent-cli grants no approvals" } } }),
            ("approval", field("command").or_else(|| field("reason"))),
        ),
        other => {
            return (
                Err(json!({
                    "code": -32601,
                    "message": format!("agent-cli does not support {other}"),
                })),
                format!(
                    "[codex-cli] codex sent the unknown request {other}; answered with an error"
                ),
            )
        }
    };
    let (what, detail) = what;
    let mut line = format!("[codex-cli] refused: codex asked for {what}");
    if let Some(detail) = detail.filter(|d| !d.trim().is_empty()) {
        let one_line = detail.split_whitespace().collect::<Vec<_>>().join(" ");
        let short: String = one_line.chars().take(200).collect();
        line.push_str(": ");
        line.push_str(&short);
        if short.len() < one_line.len() {
            line.push('…');
        }
    }
    (Ok(answer), line)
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
    fn send(&mut self, line: &str) {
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
    async fn call(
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
enum LinkState {
    /// Nothing is under way.
    Idle,
    /// A request waits for its answer.
    Waiting,
    /// Codex runs this turn.
    Running { thread: String, turn: String },
}

/// The time limit of a turn. It stands still while a hosted call is open: a
/// question may wait for the user longer than any turn is allowed to take.
struct TurnClock {
    deadline: Instant,
    /// What was left when the clock was stopped.
    left: Option<Duration>,
}

impl TurnClock {
    fn start(limit: Duration) -> Self {
        Self {
            deadline: Instant::now() + limit,
            left: None,
        }
    }

    fn stop(&mut self) {
        if self.left.is_none() {
            self.left = Some(self.deadline.saturating_duration_since(Instant::now()));
        }
    }

    fn go_on(&mut self) {
        if let Some(left) = self.left.take() {
            self.deadline = Instant::now() + left;
        }
    }

    /// The deadline as of now; far away while the clock stands.
    fn deadline(&self) -> Instant {
        match self.left {
            Some(_) => Instant::now() + Duration::from_secs(365 * 24 * 60 * 60),
            None => self.deadline,
        }
    }
}

/// A tool call of codex that agent-cli works on.
struct OpenCall {
    /// The id of the request to answer.
    id: Value,
    reply: oneshot::Receiver<HostedResult>,
}

/// The first of `calls` that has its answer, with its index. Never ends when
/// there are none.
async fn first_result(calls: &mut [OpenCall]) -> (usize, Option<HostedResult>) {
    std::future::poll_fn(|cx| {
        for (at, call) in calls.iter_mut().enumerate() {
            if let Poll::Ready(result) = Pin::new(&mut call.reply).poll(cx) {
                return Poll::Ready((at, result.ok()));
            }
        }
        Poll::Pending
    })
    .await
}

/// The link as one turn holds it, exclusively and to its end. Dropping it in
/// the middle is how a turn is cancelled, so the clean-up is in `Drop`.
struct LinkGuard {
    /// `Some` until `drop` hands it on.
    slot: Option<OwnedMutexGuard<Option<AppServer>>>,
    seq: Arc<AtomicU64>,
    inbox: VecDeque<Incoming>,
    state: LinkState,
    clock: TurnClock,
    /// The calls that wait for their result. Dropping one withdraws it.
    calls: Vec<OpenCall>,
    /// Those passed on in this turn. A call of an earlier one names its turn
    /// and is refused for that.
    seen: SeenCalls,
}

impl LinkGuard {
    /// Replace the server; `None` ends the child.
    fn set_server(&mut self, server: Option<AppServer>) {
        if let Some(slot) = self.slot.as_mut() {
            **slot = server;
        }
    }

    fn answer(&mut self, id: &Value, result: Value) {
        if let Some(server) = self.slot.as_mut().and_then(|slot| slot.as_mut()) {
            server.send(&answer_line(id, result));
        }
    }

    /// Pass a call on to the agent loop. From here on its receiver is watched
    /// by [`LinkGuard::next`], and the clock stands still.
    fn host(&mut self, id: Value, call: ToolRequest) -> ProviderEvent {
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
    fn is_first(&mut self, id: &Value) -> bool {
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
    fn turn_ended(&mut self) {
        self.state = LinkState::Idle;
        for call in std::mem::take(&mut self.calls) {
            self.answer(&call.id, codex_result(TURN_OVER, true));
        }
        self.take_refusals();
    }

    /// [`AppServer::call`], with the link dropped unless its state is known
    /// afterwards. A late answer would otherwise be read by the next request,
    /// and every later one be off by one.
    async fn call(&mut self, method: &str, params: Value) -> std::result::Result<Value, RpcError> {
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
    async fn next(&mut self) -> std::result::Result<Incoming, RpcError> {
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
                (at, result) = first_result(&mut self.calls) => {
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
    fn take_refusals(&mut self) -> Vec<String> {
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

/// Parse `thread/start`'s reply: the thread object carries the id.
fn thread_id_of(reply: &Value) -> Option<String> {
    reply
        .get("thread")
        .and_then(|t| t.get("id"))
        .and_then(|i| i.as_str())
        .map(|s| s.to_string())
}

/// The id of the turn a notification belongs to: `turnId`, or `turn.id` where
/// the whole turn is sent.
fn turn_id_of(params: &Value) -> Option<&str> {
    params
        .get("turnId")
        .or_else(|| params.get("turn").and_then(|t| t.get("id")))
        .and_then(|id| id.as_str())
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

/// Spawns the resident `codex app-server --listen stdio://` child. Of the
/// settings only `extra_args` is on its argv; the others are request
/// parameters.
async fn spawn_app_server(settings: &Settings, experimental: bool) -> Result<AppServer> {
    let bin = settings.bin.as_path();
    let mut cmd = Command::new(bin);
    cmd.arg("app-server")
        .arg("--listen")
        .arg("stdio://")
        .args(&settings.extra_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Guarantees no orphan survives agent-cli exiting or the provider
        // being dropped mid-turn.
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| {
        AppError::provider(
            "codex-cli",
            format!("failed to spawn {} app-server: {e}", bin.display()),
        )
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| AppError::provider("codex-cli", "child stdin unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::provider("codex-cli", "child stdout unavailable"))?;
    // Bounded, same rationale as the exec leg: a chatty server cannot grow
    // the queue without limit, and a momentarily-full channel drops the
    // newest line instead of ever blocking the read.
    let (stderr_tx, stderr_tail): (StderrTx, StderrRx) =
        tokio::sync::mpsc::channel(STDERR_CHANNEL_LINES);
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = stderr_tx.try_send(line);
            }
        });
    }
    Ok(AppServer {
        child,
        stdout: BufReader::new(stdout).lines(),
        stdin,
        outbox: VecDeque::new(),
        broken: None,
        experimental,
        stderr_tail,
    })
}

/// The params every thread request carries. Sent on every resume too: a new
/// child knows nothing of the last one's settings.
fn thread_params(settings: &Settings, cwd: &Path) -> Value {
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
    /// where a turn's acceptance is established (below), never on a failed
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

    async fn app_server_turn(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<EventStream<'_>> {
        let offer = self.offer(tools);
        let experimental = !self.settings.add_dir.is_empty() || !offer.is_empty();
        let (link, resident) = self.open_link(experimental).await?;
        let offered = (!offer.is_empty()).then(|| offer.fingerprint());
        let plan = self.plan_for_turn(messages, offered).await?;
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut params = thread_params(&self.settings, &cwd);
        let ephemeral = plan.session == SessionAction::None;
        let method = match &plan.session {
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
        let stream = async_stream::stream! {
            let mut link = link;
            link.clock = TurnClock::start(self.settings.turn_timeout);

            // --- Thread resolution -------------------------------------------
            let mut answer = link.call(method, params.clone()).await;
            // A resident child can die after `open_link` last looked. This leg
            // starts no turn, so it is repeated once on a new child.
            if resident && matches!(&answer, Err(e) if e.link_was_dead()) {
                match self.open_server(experimental).await {
                    Ok(server) => link.set_server(Some(server)),
                    Err(e) => {
                        yield ProviderEvent::Error { message: e.to_string() };
                        yield ProviderEvent::Done;
                        return;
                    }
                }
                answer = link.call(method, params).await;
            }
            for line in link.take_refusals() {
                yield ProviderEvent::Text { delta: format!("{line}\n") };
            }
            let thread = match answer {
                Ok(reply) => thread_id_of(&reply),
                Err(e) => {
                    if e.thread_lost() {
                        self.clear_thread().await;
                    }
                    let mut message = self.rpc_error(method, &e);
                    if offering && matches!(e, RpcError::Refused(_)) && !e.unknown_method(method) {
                        message.push_str(
                            "\n  way back   : if the tools of agent-cli are the reason, set \
                             [provider.codex-cli] agent_tools = [] to offer none",
                        );
                    }
                    yield ProviderEvent::Error { message };
                    yield ProviderEvent::Done;
                    return;
                }
            };
            let Some(thread) = thread else {
                yield ProviderEvent::Error {
                    message: self.error(
                        &format!("codex-cli: {method} carried no thread id"),
                        "the reply had no thread.id",
                    ),
                };
                yield ProviderEvent::Done;
                return;
            };

            // --- The turn ----------------------------------------------------
            let turn_params = json!({
                "threadId": thread,
                "input": [{ "type": "text", "text": plan.prompt }],
            });
            let turn = match link.call("turn/start", turn_params).await {
                Ok(reply) => match reply.pointer("/turn/id").and_then(|id| id.as_str()) {
                    Some(id) => id.to_string(),
                    // A turn runs that could be neither followed nor stopped.
                    None => {
                        link.set_server(None);
                        self.clear_thread().await;
                        yield ProviderEvent::Error {
                            message: self.error(
                                "codex-cli: turn/start carried no turn id",
                                "the reply had no turn.id",
                            ),
                        };
                        yield ProviderEvent::Done;
                        return;
                    }
                },
                Err(e) => {
                    // Refused: no turn runs, and the link stays. Anything else
                    // left the server's state unknown, and the link is gone.
                    // Either way the turn is not committed, so the thread is
                    // cleared and the next leg re-sends everything.
                    self.clear_thread().await;
                    for line in link.take_refusals() {
                        yield ProviderEvent::Text { delta: format!("{line}\n") };
                    }
                    yield ProviderEvent::Error { message: self.rpc_error("turn/start", &e) };
                    yield ProviderEvent::Done;
                    return;
                }
            };
            link.state = LinkState::Running { thread: thread.clone(), turn: turn.clone() };
            // The answer is the commit point: codex has taken the text.
            self.commit_delivery(plan.delivered, plan.system, plan.offered).await;

            // --- Notifications until the turn's end --------------------------
            let mut reader = TurnReader::new(thread, turn);
            let mut spacing = Spacing::new();
            loop {
                let failure = match link.next().await {
                    Ok(Incoming::Refused(line)) => {
                        yield ProviderEvent::Text { delta: spacing.line(&line) };
                        continue;
                    }
                    Ok(Incoming::Call(id, params)) => {
                        let call = if offer.is_empty() {
                            Err(refused_call())
                        } else {
                            offer.codex_call(&params, &reader.thread, &reader.turn)
                        };
                        match call {
                            Ok(call) => {
                                if link.is_first(&id) {
                                    yield link.host(id, call);
                                }
                            }
                            Err(answer) => {
                                link.answer(&id, answer);
                                let line = refusal(TOOL_CALL, &params).1;
                                yield ProviderEvent::Text { delta: spacing.line(&line) };
                            }
                        }
                        continue;
                    }
                    Ok(Incoming::Notice(name, params)) => match reader.feed(name, &params) {
                        None => continue,
                        Some(TurnEvent::Text { item, delta }) => {
                            yield ProviderEvent::Text { delta: spacing.text(&item, delta) };
                            continue;
                        }
                        Some(TurnEvent::Ended(result)) => {
                            link.turn_ended();
                            if result.is_ok() && !ephemeral {
                                self.record_thread(&reader.thread).await;
                            }
                            result.err()
                        }
                    },
                    // The link is dropped, which ends the child and the turn.
                    // After a time limit the thread is cleared, too: what the
                    // turn left in it is unknown. A thread recorded before a
                    // lost link stays, and a new child resumes it.
                    Err(e) => {
                        let (stage, detail) = match e {
                            RpcError::TimedOut(_) => {
                                self.clear_thread().await;
                                ("codex-cli: turn timed out", format!(
                                    "no terminal state within {:?}",
                                    self.settings.turn_timeout
                                ))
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
                        let detail = match &reader.last_error {
                            Some(cause) => format!("{detail}\n  codex said : {cause}"),
                            None => detail,
                        };
                        Some(self.error(stage, detail))
                    }
                };
                if let Some(message) = failure {
                    yield ProviderEvent::Error { message };
                }
                yield ProviderEvent::Done;
                return;
            }
        };
        Ok(Box::pin(stream))
    }

    /// One `codex exec --json` child. `items` passes each text on as it comes;
    /// `oneshot` delivers the last one when the run has succeeded, as
    /// `--output-last-message` would.
    async fn exec_turn(&self, messages: &[Message]) -> Result<EventStream<'_>> {
        let oneshot = self.settings.transport == Transport::OneShot;
        let plan = self.plan_for_turn(messages, None).await?;
        let args = build_args(&self.settings, &plan);
        let had_thread = matches!(plan.session, SessionAction::Resume(_));
        // Rides to the commit point (the clean exit below): a failed turn must
        // not advance the watermarks, so the values are cloned out of the plan
        // before the stream owns it.
        let delivered = plan.delivered;
        let system = plan.system.clone();
        let parts = spawn(&self.settings, &args, &plan.prompt).await?;
        let deadline = Instant::now() + self.settings.turn_timeout;
        let stream = async_stream::stream! {
            let mut parts = parts;
            let mut st = LineState::default();
            let mut spacing = Spacing::new();
            let mut texts = 0usize;
            // The latest message of a one-shot turn.
            let mut reply = String::new();
            // `error` items. Codex also reports with them what does not stop
            // it (an unknown model's metadata, for one), and an error event
            // marks the whole turn as failed. So they wait for its end.
            let mut item_errors: Vec<String> = Vec::new();
            let mut failure: Option<String> = None;
            loop {
                match tokio::time::timeout_at(deadline, parts.stdout.next_line()).await {
                    Err(_) => {
                        // A timed-out child is killed and the thread cleared:
                        // the next turn starts clean rather than resuming a
                        // turn whose state nobody knows.
                        let _ = parts.child.start_kill();
                        let _ = parts.child.wait().await;
                        self.clear_thread().await;
                        failure = Some(self.error(
                            "codex-cli: turn timed out",
                            format!("no result within {:?}", self.settings.turn_timeout),
                        ));
                        break;
                    }
                    Ok(Err(e)) => {
                        self.clear_thread().await;
                        failure = Some(self.error("codex-cli: read failed", e));
                        break;
                    }
                    Ok(Ok(None)) => {
                        // stdout closed: the turn is over. Codex emits no
                        // result line — EOF **is** the normal end (probed:
                        // rc=0 runs end at EOF) — so only a nonzero exit is
                        // the error path. A lost thread (the resume-not-found
                        // signature) also clears the recorded id, letting the
                        // next turn re-enter fresh.
                        let status = parts.child.wait().await;
                        let stderr = stderr_text(&mut parts.stderr_tail).await;
                        // One read of the status: success ends the turn quietly
                        // (EOF is codex's normal end), anything else is an
                        // error citing the exit state and the stderr tail.
                        let (ok, exit_text) = match &status {
                            // `ExitStatus`' Display already says "exit code N"
                            // (or "signal: ..."), so the message must not add
                            // its own "exit" again.
                            Ok(s) => (s.success(), s.to_string()),
                            Err(e) => (false, format!("wait failed: {e}")),
                        };
                        if had_thread && is_resume_not_found(&stderr) {
                            self.clear_thread().await;
                        }
                        if !ok {
                            failure = Some(self.error(
                                "codex-cli: ended without a result",
                                format!("{exit_text} {stderr}"),
                            ));
                        } else if oneshot && reply.trim().is_empty() {
                            failure = Some(self.error(
                                "codex-cli: no reply",
                                format!("codex ended without a message. {stderr}"),
                            ));
                        } else {
                            // The clean exit is the commit point: the leg was
                            // delivered in full, so the watermark may advance
                            // and the next resume leg sends only what came
                            // after it. A failed turn (timeout, read error,
                            // nonzero exit, turn.failed) leaves the watermark
                            // untouched.
                            self.commit_delivery(delivered, system, None).await;
                        }
                        break;
                    }
                    Ok(Ok(Some(line))) => {
                        let outcome = map_line(&line, &mut st);
                        if let Some(tid) = st.thread.take() {
                            self.record_thread(&tid).await;
                        }
                        for ev in outcome.events {
                            match ev {
                                ProviderEvent::Text { delta } if oneshot => reply = delta,
                                // On this wire each text is a whole message.
                                ProviderEvent::Text { delta } => {
                                    texts += 1;
                                    let delta = spacing.text(&texts.to_string(), delta);
                                    yield ProviderEvent::Text { delta };
                                }
                                ProviderEvent::Error { message } if outcome.turn_done => {
                                    failure = Some(message);
                                }
                                ProviderEvent::Error { message } => item_errors.push(message),
                                ProviderEvent::Done => {}
                                ev => yield ev,
                            }
                        }
                        if outcome.turn_done {
                            break;
                        }
                    }
                }
            }
            if oneshot {
                // No thread is kept: every turn sends the whole conversation.
                self.clear_thread().await;
                if failure.is_none() {
                    yield ProviderEvent::Text { delta: reply.trim_end().to_string() };
                }
            }
            match failure {
                // The failure comes first: the first error is taken as the
                // cause of the turn's end.
                Some(message) => {
                    yield ProviderEvent::Error { message };
                    for message in item_errors {
                        yield ProviderEvent::Error { message };
                    }
                }
                None => {
                    for error in item_errors {
                        tracing::warn!(target: "agent_cli::ai::codex_code", %error, "codex reported an error in a turn that completed");
                    }
                }
            }
            yield ProviderEvent::Done;
        };
        Ok(Box::pin(stream))
    }

    async fn record_thread(&self, tid: &str) {
        self.resume_id.lock().await.replace(tid.to_string());
    }
}

#[async_trait]
impl Provider for CodexCodeProvider {
    fn name(&self) -> &'static str {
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
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            bin: PathBuf::from("/usr/bin/codex"),
            model: None,
            transport: Transport::Items,
            session: SessionMode::Persistent,
            sandbox: DEFAULT_SANDBOX.to_string(),
            add_dir: Vec::new(),
            approval_policy: None,
            bypass_sandbox_and_approvals: false,
            skip_git_repo_check: true,
            turn_timeout: Duration::from_secs(900),
            extra_args: Vec::new(),
            app_server: false,
            agent_tools: None,
            notices: Vec::new(),
        }
    }

    fn plan(session: SessionAction) -> TurnPlan {
        TurnPlan {
            prompt: "hi".into(),
            session,
            // build_args reads neither field: they ride only to the commit
            // points inside the turn drivers.
            delivered: 0,
            system: None,
            offered: None,
        }
    }

    #[test]
    fn new_leg_args_are_probe_verifyable() {
        let args = build_args(&settings(), &plan(SessionAction::New));
        assert_eq!(
            args,
            vec![
                "--json",
                "-s",
                "workspace-write",
                "--skip-git-repo-check",
                "-"
            ]
        );
    }

    #[test]
    fn resume_leg_flags_precede_the_subcommand() {
        // Live-verified geometry: `codex exec resume [OPTIONS] [SESSION_ID]`
        // rejects exec-level flags placed after the subcommand ("unexpected
        // argument '-s' found", probe of the wired backend), while flags on
        // the exec level before it reach the resumed run.
        let args = build_args(&settings(), &plan(SessionAction::Resume("tid".into())));
        assert_eq!(
            args,
            vec![
                "--json",
                "-s",
                "workspace-write",
                "--skip-git-repo-check",
                "resume",
                "tid",
                "-"
            ]
        );
    }

    #[test]
    fn ephemeral_leg_adds_the_flag_and_never_resumes() {
        let mut s = settings();
        s.session = SessionMode::Ephemeral;
        let args = build_args(&s, &plan(SessionAction::None));
        assert!(args.contains(&"--ephemeral".to_string()));
        assert!(!args.contains(&"resume".to_string()));
    }

    #[test]
    fn sandbox_model_and_policy_flags_are_forwarded() {
        let mut s = settings();
        s.sandbox = "danger-full-access".into();
        s.model = Some("gpt-5.6-terra".into());
        s.approval_policy = Some("never".into());
        s.add_dir = vec!["/tmp".into()];
        let args = build_args(&s, &plan(SessionAction::New));
        assert!(args.windows(2).any(|w| w == ["-s", "danger-full-access"]));
        assert!(args.windows(2).any(|w| w == ["-m", "gpt-5.6-terra"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-c", "approval_policy=never"]));
        assert!(args.windows(2).any(|w| w == ["--add-dir", "/tmp"]));
    }

    #[test]
    fn bypass_and_trust_flags_are_honored() {
        let mut s = settings();
        s.bypass_sandbox_and_approvals = true;
        s.skip_git_repo_check = false;
        let args = build_args(&s, &plan(SessionAction::New));
        assert!(args.contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
        assert!(!args.contains(&"--skip-git-repo-check".to_string()));
    }

    /// `oneshot` runs the same command as `items`: JSON output, and the prompt
    /// on stdin instead of in the process list.
    #[test]
    fn oneshot_reads_json_and_keeps_the_prompt_off_the_argv() {
        let mut s = settings();
        s.transport = Transport::OneShot;
        let args = build_args(&s, &plan(SessionAction::New));
        assert_eq!(args.first().unwrap(), "--json");
        assert_eq!(args.last().unwrap(), "-");
        assert!(!args.contains(&"hi".to_string()));
        assert!(!args.contains(&"--output-last-message".to_string()));
        assert_eq!(args, build_args(&settings(), &plan(SessionAction::New)));
    }

    #[test]
    fn unknown_enum_values_are_rejected_with_the_accepted_set() {
        let mut entry = ProviderEntry {
            transport: Some("socket".into()),
            ..Default::default()
        };
        let err = Settings::from_entry(&entry, PathBuf::from("codex")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("transport"), "{msg}");
        assert!(msg.contains("items"), "{msg}");

        entry.transport = None;
        entry.session = Some("hybrid".into());
        let err = Settings::from_entry(&entry, PathBuf::from("codex")).unwrap_err();
        assert!(err.to_string().contains("session"));
    }

    fn parsed(entry: ProviderEntry) -> Result<Settings> {
        Settings::from_entry(&entry, PathBuf::from("codex"))
    }

    /// The three spellings that write the app-server into the config.
    fn written_app_server() -> Vec<ProviderEntry> {
        let entry = |transport: Option<&str>, app_server| ProviderEntry {
            transport: transport.map(Into::into),
            app_server,
            ..Default::default()
        };
        vec![
            entry(None, Some(true)),
            entry(Some("app-server"), None),
            entry(Some("app-server"), Some(true)),
        ]
    }

    fn args(list: &[&str]) -> Option<Vec<String>> {
        Some(list.iter().map(|a| a.to_string()).collect())
    }

    /// Every spelling of the wire selects it, the two together included, and
    /// takes the settings that have a counterpart in its protocol.
    #[test]
    fn a_written_app_server_takes_every_setting_with_a_counterpart() {
        for base in written_app_server() {
            let alone = parsed(base.clone()).unwrap();
            assert_eq!(alone.transport, Transport::AppServer);
            assert!(alone.notices.is_empty(), "{:?}", alone.notices);

            let full = parsed(ProviderEntry {
                skip_git_repo_check: Some(true),
                bypass_sandbox_and_approvals: Some(true),
                add_dir: args(&["."]),
                extra_args: args(&["-c", "model=whatever", "--enable=x", "--strict-config"]),
                ..base
            })
            .unwrap();
            assert_eq!(full.transport, Transport::AppServer);
            assert!(full.notices.is_empty(), "{:?}", full.notices);
        }
    }

    /// Next to a written app-server, a setting it cannot carry out is an error
    /// that names the setting, both spellings and the way out.
    #[test]
    fn a_written_app_server_rejects_what_only_exec_can_do() {
        for base in written_app_server() {
            let cases = [
                (
                    "skip_git_repo_check",
                    ProviderEntry {
                        skip_git_repo_check: Some(false),
                        ..base.clone()
                    },
                ),
                (
                    "extra_args (\"--color\")",
                    ProviderEntry {
                        extra_args: args(&["-c", "a=b", "--color", "never"]),
                        ..base.clone()
                    },
                ),
            ];
            for (name, entry) in cases {
                let msg = parsed(entry).unwrap_err().to_string();
                assert!(msg.contains("conflicts"), "{msg}");
                assert!(msg.contains(name), "expected {name} named: {msg}");
                assert!(msg.contains("app_server = true"), "{msg}");
                assert!(msg.contains("transport = \"app-server\""), "{msg}");
                assert!(msg.contains("transport = \"items\""), "{msg}");
            }
            // Empty lists ask for nothing.
            let empty = parsed(ProviderEntry {
                add_dir: Some(Vec::new()),
                extra_args: Some(Vec::new()),
                ..base
            })
            .unwrap();
            assert_eq!(empty.transport, Transport::AppServer);
        }
    }

    #[test]
    fn an_exec_transport_contradicts_app_server_true() {
        for transport in ["items", "oneshot"] {
            let msg = parsed(ProviderEntry {
                app_server: Some(true),
                transport: Some(transport.into()),
                ..Default::default()
            })
            .unwrap_err()
            .to_string();
            assert!(msg.contains("conflicts"), "{msg}");
            assert!(
                msg.contains(&format!("transport = \"{transport}\"")),
                "{msg}"
            );
            assert!(msg.contains("app_server = true"), "{msg}");
        }
    }

    /// With no wire written, a setting only `codex exec` can carry out selects
    /// `items`, and a notice names the setting.
    #[test]
    fn an_exec_only_setting_falls_back_to_items_with_a_notice() {
        let skip = ProviderEntry {
            skip_git_repo_check: Some(false),
            ..Default::default()
        };
        let extra = ProviderEntry {
            extra_args: args(&["--color", "never"]),
            ..Default::default()
        };
        for (name, entry) in [("skip_git_repo_check = false", skip), ("--color", extra)] {
            let s = parsed(entry.clone()).unwrap();
            assert_eq!(s.transport, Transport::Items);
            assert_eq!(s.notices.len(), 1, "{:?}", s.notices);
            assert!(s.notices[0].contains(name), "{}", s.notices[0]);
            assert!(
                s.notices[0].contains("transport = \"items\""),
                "{}",
                s.notices[0]
            );

            // Written out, the same mode needs no notice.
            let s = parsed(ProviderEntry {
                transport: Some("items".into()),
                ..entry
            })
            .unwrap();
            assert_eq!(s.transport, Transport::Items);
            assert!(s.notices.is_empty(), "{:?}", s.notices);
        }
    }

    #[test]
    fn a_written_exec_wire_stays_what_it_is() {
        for (transport, app_server, want) in [
            (Some("items"), None, Transport::Items),
            (Some("oneshot"), None, Transport::OneShot),
            (Some("items"), Some(false), Transport::Items),
            (None, Some(false), Transport::Items),
        ] {
            let s = parsed(ProviderEntry {
                transport: transport.map(Into::into),
                app_server,
                ..Default::default()
            })
            .unwrap();
            assert_eq!(s.transport, want);
            assert!(s.notices.is_empty(), "{:?}", s.notices);
        }
    }

    #[test]
    fn only_the_configuration_flags_pass_to_the_app_server() {
        let first = |list: &[&str]| {
            let list = args(list).unwrap();
            first_exec_only_arg(&list).map(str::to_string)
        };
        assert_eq!(
            first(&["-c", "a=b", "--config", "c=d", "--config=e=f"]),
            None
        );
        assert_eq!(first(&["--enable", "x", "--disable", "y"]), None);
        assert_eq!(
            first(&["--enable=x", "--disable=y", "--strict-config"]),
            None
        );
        // The value of a flag is not looked at as a flag.
        assert_eq!(first(&["-c", "--color"]), None);
        assert_eq!(first(&["-c", "a=b", "--color"]), Some("--color".into()));
        assert_eq!(first(&["-c"]), Some("-c".into()));
        assert_eq!(first(&["-i", "pic.png"]), Some("-i".into()));
    }

    fn params_of(tweak: impl FnOnce(&mut Settings)) -> Value {
        let mut s = settings();
        s.transport = Transport::AppServer;
        tweak(&mut s);
        thread_params(&s, Path::new("/work"))
    }

    #[test]
    fn thread_params_carry_the_settings() {
        let p = params_of(|_| {});
        let want = json!({"cwd":"/work","sandbox":"workspace-write","approvalPolicy":"never"});
        assert_eq!(p, want);

        let p = params_of(|s| {
            s.sandbox = "read-only".into();
            s.model = Some("m".into());
            s.approval_policy = Some("on-request".into());
            s.add_dir = vec!["/abs".into(), "rel".into()];
        });
        assert_eq!(p["sandbox"], "read-only");
        assert_eq!(p["model"], "m");
        assert_eq!(p["approvalPolicy"], "on-request");
        assert_eq!(
            p["runtimeWorkspaceRoots"],
            json!(["/work", "/abs", "/work/rel"])
        );

        let p = params_of(|s| {
            s.bypass_sandbox_and_approvals = true;
            s.approval_policy = Some("on-request".into());
        });
        assert_eq!(p["sandbox"], "danger-full-access");
        assert_eq!(p["approvalPolicy"], "never");

        // A policy in `extra_args` is not overridden by the default.
        let p = params_of(|s| {
            s.extra_args = args(&["-c", "approval_policy=on-request"]).unwrap();
        });
        assert!(p.get("approvalPolicy").is_none(), "{p}");
    }

    #[test]
    fn the_approval_policy_is_read_as_codex_reads_it() {
        assert_eq!(approval_param("never"), "never");
        assert_eq!(approval_param("\"never\""), "never");
        assert_eq!(approval_param("on-failure"), "on-request");
        assert_eq!(
            approval_param("{granular={rules=false}}"),
            json!({"granular":{"rules":false}})
        );
        let s = parsed(ProviderEntry {
            approval_policy: Some("on-failure".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(s.transport, Transport::AppServer);
        assert_eq!(s.notices.len(), 1, "{:?}", s.notices);
        assert!(s.notices[0].contains("on-failure") && s.notices[0].contains("on-request"));
        // `codex exec` reads the value itself.
        let s = parsed(ProviderEntry {
            approval_policy: Some("on-failure".into()),
            transport: Some("items".into()),
            ..Default::default()
        })
        .unwrap();
        assert!(s.notices.is_empty());
    }

    /// `codex exec` cannot call tools of agent-cli, whichever setting chose it.
    #[test]
    fn written_agent_tools_need_the_app_server() {
        let entry = |tools: &[&str], transport: Option<&str>, app_server| ProviderEntry {
            agent_tools: args(tools),
            transport: transport.map(Into::into),
            app_server,
            ..Default::default()
        };
        let fallback = ProviderEntry {
            skip_git_repo_check: Some(false),
            ..entry(&["bash"], None, None)
        };
        for (entry, wire, remedy) in [
            (
                entry(&["bash"], Some("items"), None),
                "\"items\"",
                "transport = \"app-server\"",
            ),
            (
                entry(&["mcp"], Some("oneshot"), None),
                "\"oneshot\"",
                "transport = \"app-server\"",
            ),
            (
                entry(&["all"], None, Some(false)),
                "\"items\"",
                "remove app_server = false",
            ),
            (fallback, "\"items\"", "remove skip_git_repo_check = false"),
        ] {
            let msg = parsed(entry.clone()).unwrap_err().to_string();
            assert!(msg.contains("agent_tools conflicts"), "{msg}");
            assert!(msg.contains(wire) && msg.contains(remedy), "{msg}");
            assert!(msg.contains("set it to []"), "{msg}");
            // Empty or left out it asks for nothing, and nothing is offered.
            for none in [Some(Vec::new()), None] {
                let s = parsed(ProviderEntry {
                    agent_tools: none,
                    ..entry.clone()
                })
                .unwrap();
                assert!(!s.offers_tools());
            }
        }
        assert!(parsed(entry(&["bash"], None, None)).unwrap().offers_tools());
        assert!(parsed(entry(&[], Some("app-server"), None)).is_ok_and(|s| !s.offers_tools()));
        assert!(parsed(ProviderEntry::default()).unwrap().offers_tools());
    }

    #[test]
    fn two_messages_of_a_turn_are_a_blank_line_apart() {
        let joined = |parts: &[(&str, &str)]| {
            let mut spacing = Spacing::new();
            let text = |(item, t): &(&str, &str)| spacing.text(item, t.to_string());
            parts.iter().map(text).collect::<String>()
        };
        for (parts, want) in [
            (
                &[("1", "Hel"), ("1", "lo"), ("2", "FINAL")][..],
                "Hello\n\nFINAL",
            ),
            (&[("1", "a\n"), ("2", "b")], "a\n\nb"),
            (&[("1", "a\n\n"), ("2", "b")], "a\n\nb"),
            (&[("1", "a\n\n\n"), ("2", "b")], "a\n\n\nb"),
            (&[("1", "a"), ("2", "\n\nb")], "a\n\nb"),
            (&[("1", "a"), ("2", "\nb")], "a\n\nb"),
            // The line feeds can come one by one.
            (
                &[("1", "a"), ("2", "\n"), ("2", "\n"), ("2", "b")],
                "a\n\nb",
            ),
            (&[("1", "a"), ("2", "\n"), ("2", "b")], "a\n\nb"),
            (&[("1", ""), ("2", "b"), ("3", "")], "b"),
            // One message stays what it is.
            (&[("1", "\n\na\n"), ("1", "b\n\n\n")], "\n\na\nb\n\n\n"),
        ] {
            assert_eq!(joined(parts), want, "{parts:?}");
        }
        let mut spacing = Spacing::new();
        assert_eq!(spacing.line("x"), "x\n");
        assert_eq!(spacing.text("1", "a".into()), "a");
        assert_eq!(spacing.line("x"), "\nx\n");
        assert_eq!(spacing.text("1", "b".into()), "b");
        assert_eq!(spacing.line("x"), "\nx\n");
        assert_eq!(spacing.text("2", "c".into()), "\nc");
    }

    #[test]
    fn defaults_match_the_documented_ones() {
        let s = Settings::from_entry(&ProviderEntry::default(), PathBuf::from("codex")).unwrap();
        assert_eq!(s.transport, Transport::AppServer);
        assert!(s.notices.is_empty());
        assert_eq!(s.session, SessionMode::Persistent);
        assert_eq!(s.sandbox, "workspace-write");
        assert!(s.skip_git_repo_check);
        assert!(!s.bypass_sandbox_and_approvals);
        assert_eq!(s.turn_timeout, Duration::from_secs(900));
        assert!(s.extra_args.is_empty());
    }

    /// Each known request gets its own form of a refusal.
    #[test]
    fn every_known_server_request_is_refused_in_its_form() {
        let denied = json!({"decision":{"denied":{"rejection":"agent-cli grants no approvals"}}});
        for (method, want) in [
            (
                "item/commandExecution/requestApproval",
                json!({"decision":"decline"}),
            ),
            (
                "item/fileChange/requestApproval",
                json!({"decision":"decline"}),
            ),
            (
                "item/permissions/requestApproval",
                json!({"permissions":{},"scope":"turn"}),
            ),
            ("item/tool/requestUserInput", json!({"answers":{}})),
            (
                "mcpServer/elicitation/request",
                json!({"action":"decline","content":null,"_meta":null}),
            ),
            ("item/tool/call", json!({"contentItems":[],"success":false})),
            ("applyPatchApproval", denied.clone()),
            ("execCommandApproval", denied),
        ] {
            let (answer, line) = refusal(method, &json!({}));
            assert_eq!(answer.unwrap(), want, "{method}");
            assert!(line.contains("refused"), "{line}");
        }
        let (answer, line) = refusal("item/new/thing", &Value::Null);
        assert_eq!(answer.unwrap_err()["code"], -32601);
        assert!(line.contains("item/new/thing"), "{line}");

        let (_, line) = refusal(
            "item/commandExecution/requestApproval",
            &json!({"command":"rm\n-rf x"}),
        );
        assert!(line.ends_with(": rm -rf x"), "{line}");
        let (_, line) = refusal("execCommandApproval", &json!({"command":["ls","-l"]}));
        assert!(line.ends_with(": ls -l"), "{line}");
    }

    fn events(lines: &[&str]) -> (Vec<ProviderEvent>, bool, Option<String>) {
        let mut st = LineState::default();
        let mut out = Vec::new();
        let mut done = false;
        for l in lines {
            let outcome = map_line(l, &mut st);
            out.extend(outcome.events);
            if outcome.turn_done {
                done = true;
                break;
            }
        }
        (out, done, st.thread.clone())
    }

    fn text_of(evs: &[ProviderEvent]) -> String {
        evs.iter()
            .filter_map(|e| match e {
                ProviderEvent::Text { delta } => Some(delta.clone()),
                _ => None,
            })
            .collect()
    }

    /// The probe-recorded fresh-leg transcript, verbatim shapes.
    #[test]
    fn fresh_leg_stream_maps_to_text_and_pins_the_thread() {
        let (evs, done, thread) = events(&[
            r#"{"type":"thread.started","thread_id":"01a1aa4b-7794-7982-a688-b57decc9a63d"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"P1OK"}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":12702,"cached_input_tokens":9984,"cache_write_input_tokens":0,"output_tokens":7,"reasoning_output_tokens":0}}"#,
        ]);
        assert_eq!(text_of(&evs), "P1OK");
        assert!(!done); // EOF ends the turn, not turn.completed
        assert_eq!(
            thread.as_deref(),
            Some("01a1aa4b-7794-7982-a688-b57decc9a63d")
        );
        assert!(!evs.iter().any(|e| matches!(e, ProviderEvent::Done)));
    }

    /// The probe-recorded delegation transcript: command_execution items are
    /// observed but never become tool events.
    #[test]
    fn command_execution_items_never_become_tool_events() {
        let (evs, done, _) = events(&[
            r#"{"type":"thread.started","thread_id":"tid"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"I’ll run the requested command."}}"#,
            r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"/bin/bash -lc 'echo BIPROBE9'","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"/bin/bash -lc 'echo BIPROBE9'","aggregated_output":"BIPROBE9\n","exit_code":0,"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"DELEG1"}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":26343}}"#,
        ]);
        assert_eq!(text_of(&evs), "I’ll run the requested command.DELEG1");
        assert!(!evs
            .iter()
            .any(|e| matches!(e, ProviderEvent::ToolUse { .. })));
        assert!(!done);
    }

    #[test]
    fn turn_failed_yields_error_then_done_and_ends_the_turn() {
        let (evs, done, _) = events(&[
            r#"{"type":"thread.started","thread_id":"tid"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"error","message":"The 'no-such-model-xyz' model is not supported when using Codex with a ChatGPT account."}"#,
            r#"{"type":"turn.failed","error":{"message":"The 'no-such-model-xyz' model is not supported when using Codex with a ChatGPT account."}}"#,
            r#"{"type":"turn.completed"}"#,
        ]);
        assert!(done);
        assert!(matches!(
            &evs[0],
            ProviderEvent::Error { message } if message.contains("no-such-model-xyz")
        ));
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
    }

    #[test]
    fn item_error_is_forwarded_without_ending_the_turn() {
        let (evs, done, _) = events(&[
            r#"{"type":"item.completed","item":{"id":"item_0","type":"error","message":"Model metadata for `no-such-model-xyz` not found."}}"#,
        ]);
        assert!(!done);
        assert!(matches!(
            &evs[0],
            ProviderEvent::Error { message } if message.contains("no-such-model-xyz")
        ));
    }

    #[test]
    fn unknown_and_unparsable_lines_are_ignored() {
        let (evs, done, _) = events(&[
            r#"{"type":"turn.started"}"#,
            "not json at all",
            "",
            r#"{"type":"something_new","payload":1}"#,
        ]);
        assert!(evs.is_empty());
        assert!(!done);
    }

    #[test]
    fn resume_not_found_matches_only_the_probe_recorded_signature() {
        assert!(is_resume_not_found(
            "Error: thread/resume: thread/resume failed: no rollout found for thread id 00000000-0000-0000-0000-000000000000 (code -32600)"
        ));
        assert!(!is_resume_not_found(
            "Not inside a trusted directory and --skip-git-repo-check was not specified."
        ));
        assert!(!is_resume_not_found(
            "The 'no-such-model-xyz' model is not supported when using Codex with a ChatGPT account."
        ));
    }

    #[test]
    fn new_user_text_sends_only_undelivered_turns() {
        let messages = vec![
            Message::User {
                content: "first".into(),
            },
            Message::Assistant {
                content: "reply".into(),
                tool_calls: vec![],
                reasoning_content: None,
            },
            Message::User {
                content: "second".into(),
            },
        ];
        assert_eq!(join_user_since(&messages, 0), "first\n\nsecond");
        assert_eq!(join_user_since(&messages, 2), "second");
        assert_eq!(join_user_since(&messages, 3), "");
    }

    #[test]
    fn fresh_prompt_names_the_calls_agent_cli_ran() {
        let messages = vec![
            Message::Assistant {
                content: String::new(),
                tool_calls: vec![crate::ai::ToolCall {
                    id: "hosted-1".into(),
                    name: "list_agents".into(),
                    arguments: serde_json::json!({}),
                }],
                reasoning_content: None,
            },
            Message::ToolResult {
                tool_use_id: "hosted-1".into(),
                content: "bob".into(),
                is_error: false,
            },
        ];
        assert_eq!(
            fresh_prompt(&messages),
            "Assistant: (tool call: list_agents {})\n\nTool result: bob"
        );
    }

    #[test]
    fn fresh_prompt_prepends_the_system_text() {
        let messages = vec![
            Message::System {
                content: "be terse".into(),
            },
            Message::User {
                content: "hello".into(),
            },
            Message::Assistant {
                content: "hi".into(),
                tool_calls: vec![],
                reasoning_content: None,
            },
            Message::User {
                content: "again".into(),
            },
        ];
        let text = fresh_prompt(&messages);
        assert!(text.starts_with("be terse\n\n"), "{text}");
        assert!(text.contains("User: hello"));
        assert!(text.contains("Assistant: hi"));
        assert!(text.trim_end().ends_with("User: again"));
    }

    #[test]
    fn resolve_bin_rejects_a_missing_executable() {
        let err = resolve_bin("definitely-not-a-real-binary-xyz").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("definitely-not-a-real-binary-xyz"), "{msg}");
        assert!(msg.contains("bin"), "{msg}");
    }

    #[cfg(unix)]
    mod stub {
        use super::*;
        use futures::StreamExt;
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        /// Write an executable stub that stands in for `codex`.
        fn stub_bin(dir: &std::path::Path, body: &str) -> PathBuf {
            let path = dir.join("codex-stub.sh");
            let mut f = std::fs::File::create(&path).unwrap();
            writeln!(f, "#!/bin/sh\n{body}").unwrap();
            // Close before exec: a still-open writer makes the exec fail with
            // ETXTBSY.
            drop(f);
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
            path
        }

        fn provider(bin: PathBuf, tweak: impl FnOnce(&mut Settings)) -> CodexCodeProvider {
            let mut settings = super::tests::settings();
            settings.bin = bin;
            tweak(&mut settings);
            CodexCodeProvider::new(
                settings,
                ProviderContext {
                    config_path: PathBuf::from("/tmp/config.toml"),
                    api_key_env: None,
                    api_key_mask: None,
                },
            )
        }

        async fn drain(stream: &mut EventStream<'_>) -> Vec<ProviderEvent> {
            let mut out = Vec::new();
            while let Some(ev) = stream.next().await {
                let done = matches!(ev, ProviderEvent::Done);
                out.push(ev);
                if done {
                    break;
                }
            }
            out
        }

        fn user(text: &str) -> Message {
            Message::User {
                content: text.into(),
            }
        }

        /// Run one turn to completion, absorbing the fixture-only ETXTBSY race
        /// (a provider spawn failure surfaces as `Err`, a one-shot spawn
        /// failure as an `Error` event).
        async fn run_turn(p: &CodexCodeProvider, messages: &[Message]) -> Vec<ProviderEvent> {
            for _ in 0..50 {
                match p.complete_stream(messages, &[]).await {
                    Ok(mut stream) => {
                        let evs = drain(&mut stream).await;
                        drop(stream);
                        let busy = matches!(
                            evs.first(),
                            Some(ProviderEvent::Error { message }) if message.contains("Text file busy")
                        );
                        if !busy {
                            return evs;
                        }
                    }
                    Err(e) if e.to_string().contains("Text file busy") => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Err(e) => panic!("complete_stream failed: {e}"),
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("stub stayed busy");
        }

        /// Two turns on one stub conversation: the first leg is `exec`, the
        /// second `resume` — and the prompt rode stdin on both.
        #[tokio::test]
        async fn second_leg_resumes_the_thread_the_first_opened() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(
                dir.path(),
                r#"
resume=no
for a in "$@"; do [ "$a" = resume ] && resume=yes; done
if [ "$resume" = yes ]; then
  printf '{"type":"thread.started","thread_id":"tid-a"}\n'
  printf '{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"leg2"}}\n'
else
  printf '{"type":"thread.started","thread_id":"tid-a"}\n'
  printf '{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"leg1"}}\n'
fi
"#,
            );
            let p = provider(bin, |_| {});
            let evs = run_turn(&p, &[user("one")]).await;
            assert_eq!(super::tests::text_of(&evs), "leg1");
            assert_eq!(*p.resume_id.lock().await, Some("tid-a".into()));

            let history = vec![
                user("one"),
                Message::Assistant {
                    content: "leg1".into(),
                    tool_calls: vec![],
                    reasoning_content: None,
                },
                user("two"),
            ];
            let evs = run_turn(&p, &history).await;
            assert_eq!(super::tests::text_of(&evs), "leg2");
        }

        #[tokio::test]
        async fn non_zero_exit_yields_one_error_then_done() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(
                dir.path(),
                "echo 'no rollout found for thread id x (code -32600)' >&2\nexit 1",
            );
            let p = provider(bin, |_| {});
            let evs = run_turn(&p, &[user("hi")]).await;
            assert_eq!(evs.len(), 2);
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message } if message.contains("no rollout found"))
            );
            assert!(matches!(evs[1], ProviderEvent::Done));
        }

        #[tokio::test]
        async fn a_stuck_child_times_out_and_the_provider_recovers() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(dir.path(), "sleep 30");
            // Generous enough that spawning the stub under a loaded test run
            // cannot be mistaken for the timeout under test.
            let p = provider(bin, |s| s.turn_timeout = Duration::from_secs(2));
            let evs = run_turn(&p, &[user("hi")]).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message } if message.contains("timed out"))
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            // The dead thread was cleared, so the next turn starts fresh.
            assert!(p.resume_id.lock().await.is_none());
        }

        /// Only the last message, in one event, from the JSON lines of a run that
        /// got its prompt on stdin.
        #[tokio::test]
        async fn oneshot_delivers_only_the_last_message() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(
                dir.path(),
                r#"
prompt=$(cat)
printf '{"type":"thread.started","thread_id":"tid-a"}\n'
printf '{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"first"}}\n'
printf '{"type":"item.completed","item":{"id":"j","type":"agent_message","text":"got %s"}}\n' "$prompt"
"#,
            );
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            let evs = run_turn(&p, &[user("hi")]).await;
            assert_eq!(evs.len(), 2, "{evs:?}");
            assert_eq!(super::tests::text_of(&evs), "got User: hi");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            // Sessionless by design: no thread survives the one-shot leg.
            assert!(p.resume_id.lock().await.is_none());
            assert!(!p.capabilities().streaming);
        }

        #[tokio::test]
        async fn oneshot_without_a_reply_or_with_a_failed_run_is_an_error() {
            let dir = tempfile::tempdir().unwrap();
            for (body, want) in [
                ("cat >/dev/null", "no reply"),
                ("cat >/dev/null; echo boom >&2; exit 3", "boom"),
                (
                    r#"cat >/dev/null
printf '{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"interim"}}\n'
echo boom >&2; exit 3"#,
                    "boom",
                ),
            ] {
                let bin = stub_bin(dir.path(), body);
                let p = provider(bin, |s| s.transport = Transport::OneShot);
                let evs = run_turn(&p, &[user("hi")]).await;
                assert!(
                    matches!(&evs[0], ProviderEvent::Error { message } if message.contains(want)),
                    "{evs:?}"
                );
                assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            }
        }

        /// Codex reports with an `error` item also what does not stop it. Only
        /// a run that failed makes it an error of the turn, after the failure
        /// itself.
        #[tokio::test]
        async fn items_an_error_item_counts_only_when_the_run_fails() {
            let dir = tempfile::tempdir().unwrap();
            let lines = r#"cat >/dev/null
printf '{"type":"item.completed","item":{"id":"e","type":"error","message":"metadata not found"}}\n'
printf '{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"fine"}}\n'
"#;
            let p = provider(stub_bin(dir.path(), lines), |_| {});
            let evs = run_turn(&p, &[user("hi")]).await;
            assert_eq!(super::tests::text_of(&evs), "fine");
            assert_eq!(evs.len(), 2, "{evs:?}");

            let failing = format!(
                "{lines}printf '{{\"type\":\"turn.failed\",\"error\":{{\"message\":\"no quota\"}}}}\\n'\nexit 1"
            );
            let p = provider(stub_bin(dir.path(), &failing), |_| {});
            let evs = run_turn(&p, &[user("hi")]).await;
            let errors: Vec<&str> = evs
                .iter()
                .filter_map(|e| match e {
                    ProviderEvent::Error { message } => Some(message.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(errors, ["no quota", "metadata not found"]);
        }

        #[tokio::test]
        async fn eof_with_success_ends_the_turn_even_without_a_result_line() {
            let dir = tempfile::tempdir().unwrap();
            // No JSONL at all: codex's normal run shape ends at EOF.
            let bin = stub_bin(dir.path(), "# nothing on stdout");
            let p = provider(bin, |_| {});
            let evs = run_turn(&p, &[user("hi")]).await;
            assert!(evs.len() == 1 || evs.len() == 2, "{evs:?}");
            assert!(
                !evs.iter().any(|e| matches!(e, ProviderEvent::Error { .. })),
                "a successful EOF must not be an error: {evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            // EOF-with-success is also the items commit point: the watermark
            // advanced to the delivered history length.
            assert_eq!(*p.sent.lock().await, 1);
        }

        #[tokio::test]
        async fn a_failed_items_turn_leaves_the_watermarks_untouched_and_the_next_leg_resends() {
            let dir = tempfile::tempdir().unwrap();
            // The stub always fails its run (nonzero exit), so its turn can
            // never commit. Each prompt it reads from stdin is appended to an
            // absolute log path (`$LOG` is injected via the argv tail; the
            // child's cwd is the test process's, not `dir`), so the watermarked
            // re-send can be compared against what the first leg carried.
            let prompts_log = dir.path().join("prompts.log");
            let log_arg = prompts_log.to_str().unwrap().to_string();
            let bin = stub_bin(
                dir.path(),
                &format!(
                    r#"
prompt=$(cat)
printf '%s\n' "$prompt" >> "{log_arg}"
echo 'no rollout found for thread id x (code -32600)' >&2
exit 1
"#,
                    log_arg = log_arg
                ),
            );
            let p = provider(bin, |_| {});
            let evs = run_turn(&p, &[user("one")]).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message } if message.contains("no rollout found")),
                "{evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            // No commit happened: the sent watermark stayed at zero.
            assert_eq!(*p.sent.lock().await, 0);

            // The next turn still carries the whole conversation, not just the
            // delta, because the failed leg never advanced the watermark.
            let evs = run_turn(&p, &[user("one"), user("two")]).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message } if message.contains("no rollout found")),
                "{evs:?}"
            );
            assert_eq!(*p.sent.lock().await, 0);

            // Both legs carried flat, complete history: leg 1 just `one`, leg 2
            // `one` AND `two` — never a delta-only "two". (A prompt is itself
            // multi-line, so the log is compared whole, not line-by-line.)
            let prompts = std::fs::read_to_string(&prompts_log).unwrap();
            assert_eq!(prompts, "User: one\nUser: one\n\nUser: two\n");
        }

        // --- App-server mode ----------------------------------------------------
        //
        // The stub speaks JSON-RPC 2.0 over stdio: it answers `initialize`,
        // `thread/start`/`thread/resume` and `turn/start`, streaming two
        // notifications and a terminal one per turn.

        /// An app-server stub: `initialize` is answered, the thread request is
        /// answered with thread id `tid-j`, a `turn/start` streams the reply
        /// text and closes the turn. The stub appends its pid to a count file
        /// derived from its own path (`<stub>.spawns`) — no env var is needed:
        /// `spawn_app_server` passes no environment, by design.
        fn app_server_stub_bin(dir: &std::path::Path) -> PathBuf {
            stub_bin(
                dir,
                r#"
echo $$ >> "$0.spawns"
printf '%s\n' '{"jsonrpc":"2.0","id":0,"method":"initialize/reply"}' >/dev/null
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"hel"}}'
      printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"apple"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
  esac
done
"#,
            )
        }

        /// One app-server turn driven manually (run_turn re-spawns on Err, which
        /// would mask the failure shapes under test), absorbing the fixture-only
        /// ETXTBSY race the same way `run_turn` does.
        async fn run_app_turn(p: &CodexCodeProvider, messages: &[Message]) -> Vec<ProviderEvent> {
            for _ in 0..50 {
                match p.complete_stream(messages, &[]).await {
                    Ok(mut stream) => {
                        let evs = drain(&mut stream).await;
                        drop(stream);
                        let busy = matches!(
                            evs.first(),
                            Some(ProviderEvent::Error { message }) if message.contains("Text file busy")
                        );
                        if !busy {
                            return evs;
                        }
                    }
                    Err(e) if e.to_string().contains("Text file busy") => {}
                    // Link-level failures (spawn/initialize/timeout) surface
                    // from `complete_stream` itself, before any event: shape
                    // them like the events a mid-stream link error would be.
                    Err(e) => return vec![ProviderEvent::Error { message: e.to_string() }, ProviderEvent::Done],
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("stub stayed busy");
        }

        #[tokio::test]
        async fn appserver_stream_a_turn_in_token_deltas_and_records_the_thread() {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("codex-stub.sh.spawns");
            let bin = app_server_stub_bin(dir.path());
            let p = provider(bin, |s| s.transport = Transport::AppServer);
            let evs = run_app_turn(&p, &[user("hi")]).await;
            // Token deltas first, the completed-item replay swallowed.
            assert_eq!(super::tests::text_of(&evs), "aphel");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));
            // One child was spawned (and stays resident for the next turn).
            assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
        }

        #[tokio::test]
        async fn appserver_a_dead_link_is_respawned_and_the_turn_retried() {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("codex-stub.sh.spawns");
            let bin = app_server_stub_bin(dir.path());
            let p = provider(bin, |s| s.transport = Transport::AppServer);
            // Turn 1 opens the link (and records the thread).
            let evs = run_app_turn(&p, &[user("hi")]).await;
            assert_eq!(super::tests::text_of(&evs), "aphel");
            assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));

            // The child is killed behind the provider's back — the link's slot
            // still holds the corpse. (The stub exits instantly on stdin EOF,
            // but here the corpse is what the next turn must reap.)
            let corpse = {
                let mut slot = p.server.lock().await;
                let mut server: AppServer = slot.take().expect("link recorded");
                assert!(server.child.try_wait().expect("wait probe").is_none());
                server.child.start_kill().expect("kill");
                // Reap it so the next `try_wait` sees the exit — the exact
                // state a `kill -9`ed child leaves behind between turns.
                while server.child.try_wait().expect("wait").is_none() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                *slot = Some(server);
                ()
            };
            let _ = corpse;

            // Turn 2 must not fail with a broken pipe: the dead child is
            // reaped and a fresh one spawned (count 2), and the resume leg
            // (`thread/resume` to the fresh server, whose rollouts the real
            // codex persists) answers like the stub always does.
            let evs = run_app_turn(&p, &[user("hi"), user("again")]).await;
            assert_eq!(super::tests::text_of(&evs), "aphel");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
        }

        #[tokio::test]
        async fn appserver_a_link_killed_after_reaping_still_fails_cleanly_when_unreopenable() {
            let dir = tempfile::tempdir().unwrap();
            // A stub whose `initialize` is never answered: every respawn hangs
            // until the deadline — the retry path must surface a clean error,
            // not a broken pipe and not a hang.
            let bin = stub_bin(
                dir.path(),
                r#"
while IFS= read -r line; do
  case "$line" in
    *"turn/start"*|*"thread/"*) ;; # never answered
  esac
done
"#,
            );
            let p = provider(bin, |s| {
                s.transport = Transport::AppServer;
                s.turn_timeout = Duration::from_secs(1);
            });
            // Turn 1: `initialize` never answers -> the link cannot be opened
            // at all -> the turn fails cleanly with a timeout.
            let evs = run_app_turn(&p, &[user("hi")]).await;
            assert!(matches!(&evs[0], ProviderEvent::Error { message } if message.contains("timed out")));
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        }

        /// A failed items leg must leave the watermarks untouched — even when
        /// the leg streamed text before failing (partial delivery is still not
        /// a commit). The stub logs each prompt it read from stdin (absolute
        /// path: the child's cwd is the test process's, not `dir`), so the
        /// re-send can be compared against what leg 1 carried.
        #[tokio::test]
        async fn items_a_failed_leg_leaves_the_watermarks_untouched_and_the_next_leg_resends() {
            let dir = tempfile::tempdir().unwrap();
            // The stub logs the prompt it read from stdin (via an absolute
            // path — the child's cwd is the test process's, not `dir`), so
            // leg 2's payload can be compared against leg 1's.
            let prompts_log = dir.path().join("prompts.log");
            let log_arg = prompts_log.to_str().unwrap().to_string();
            let bin = stub_bin(
                dir.path(),
                &format!(
                    r#"
prompt=$(cat)
printf '%s\n' "$prompt" >> "{log_arg}"
resume=no
for a in "$@"; do [ "$a" = resume ] && resume=yes; done
if [ "$resume" = yes ]; then
  printf '{{"type":"thread.started","thread_id":"tid-a"}}\n'
  printf '{{"type":"item.completed","item":{{"id":"i","type":"agent_message","text":"leg2"}}}}\n'
else
  printf '{{"type":"thread.started","thread_id":"tid-a"}}\n'
  printf '{{"type":"item.completed","item":{{"id":"i","type":"agent_message","text":"leg1"}}}}\n'
  echo "boom" >&2
  exit 3
fi
"#,
                    log_arg = log_arg
                ),
            );
            let p = provider(bin, |_| {});
            let evs = run_turn(&p, &[user("one")]).await;
            // Deltas streamed before the failure still surface; the failure
            // (rc=3 with a stderr tail) ends the turn as an error.
            assert_eq!(super::tests::text_of(&evs), "leg1");
            assert!(
                matches!(&evs[1], ProviderEvent::Error { message } if message.contains("exit status: 3")),
                "{evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            // The failed leg did NOT commit — even though its text streamed:
            // the watermark is still at zero. (The thread id itself was
            // recorded before the failure and survives: rollout files live on
            // disk irrespective of the turn's outcome.)
            assert_eq!(*p.sent.lock().await, 0);

            // The next leg re-sends the FULL text (nothing was committed), not
            // only the delta `two` — while still resuming the thread codex
            // already opened (the stub emits `thread.started` again).
            let history = vec![user("one"), user("two")];
            let evs = run_turn(&p, &history).await;
            assert_eq!(super::tests::text_of(&evs), "leg2");
            assert_eq!(p.resume_id.lock().await.as_deref(), Some("tid-a"));
            assert_eq!(*p.sent.lock().await, 2);
            // Leg 2's payload: the whole undelivered history, flattened. (A
            // prompt is itself multi-line, so the log is compared whole.)
            let prompts = std::fs::read_to_string(&prompts_log).unwrap();
            assert_eq!(prompts, "User: one\none\n\ntwo\n");
        }

        /// The clean exit at EOF is the items commit point: the leg's watermark
        /// advance, so a subsequent resume carries only the turn that came
        /// after it.
        #[tokio::test]
        async fn items_a_committed_leg_advances_the_watermark() {
            let dir = tempfile::tempdir().unwrap();
            // The stub logs the prompt it read from stdin (via an absolute
            // path — the child's cwd is the test process's, not `dir`), so
            // leg 2's resume payload can be compared against leg 1's.
            let prompts_log = dir.path().join("prompts.log");
            let log_arg = prompts_log.to_str().unwrap().to_string();
            let bin = stub_bin(
                dir.path(),
                &format!(
                    r#"
prompt=$(cat)
printf '%s\n' "$prompt" >> "{log_arg}"
resume=no
for a in "$@"; do [ "$a" = resume ] && resume=yes; done
if [ "$resume" = yes ]; then
  printf '{{"type":"thread.started","thread_id":"tid-a"}}\n'
  printf '{{"type":"item.completed","item":{{"id":"i","type":"agent_message","text":"leg2"}}}}\n'
else
  printf '{{"type":"thread.started","thread_id":"tid-a"}}\n'
  printf '{{"type":"item.completed","item":{{"id":"i","type":"agent_message","text":"leg1"}}}}\n'
fi
"#,
                    log_arg = log_arg
                ),
            );
            let p = provider(bin, |_| {});
            let evs = run_turn(&p, &[user("one")]).await;
            assert_eq!(super::tests::text_of(&evs), "leg1");
            // The committed leg advanced the watermark to the history length.
            assert_eq!(*p.sent.lock().await, 1);

            let history = vec![
                user("one"),
                Message::Assistant {
                    content: "leg1".into(),
                    tool_calls: vec![],
                    reasoning_content: None,
                },
                user("two"),
            ];
            let evs = run_turn(&p, &history).await;
            assert_eq!(super::tests::text_of(&evs), "leg2");
            assert_eq!(*p.sent.lock().await, 3);
            // The resume carried only the undelivered turn (`two`, raw — the
            // joined-by-blank-line user text), not the already-committed
            // `User: one`. (A prompt is itself multi-line, so the log is
            // compared whole.)
            let prompts = std::fs::read_to_string(&prompts_log).unwrap();
            assert_eq!(prompts, "User: one\ntwo\n");
        }

        /// Even with no items at all a rc=0 run ends the turn without an
        /// error — and still commits, so the next resume leg does not repeat
        /// this leg's (empty) delivery.
        #[tokio::test]
        async fn items_an_empty_clean_eof_leg_still_commits() {
            let dir = tempfile::tempdir().unwrap();
            // The stub logs the prompt it read from stdin (via an absolute
            // path — the child's cwd is the test process's, not `dir`), so
            // leg 2's resume payload can be compared against leg 1's.
            let prompts_log = dir.path().join("prompts.log");
            let log_arg = prompts_log.to_str().unwrap().to_string();
            let bin = stub_bin(
                dir.path(),
                &format!(
                    r#"
prompt=$(cat)
printf '%s\n' "$prompt" >> "{log_arg}"
resume=no
for a in "$@"; do [ "$a" = resume ] && resume=yes; done
if [ "$resume" = yes ]; then
  printf '{{"type":"thread.started","thread_id":"tid-a"}}\n'
  printf '{{"type":"item.completed","item":{{"id":"i","type":"agent_message","text":"leg2"}}}}\n'
else
  printf '{{"type":"thread.started","thread_id":"tid-a"}}\n'
  : # nothing else on stdout — no items at all
fi
"#,
                    log_arg = log_arg
                ),
            );
            let p = provider(bin, |_| {});
            let evs = run_turn(&p, &[user("one")]).await;
            assert!(evs.len() == 1 || evs.len() == 2, "{evs:?}");
            assert!(
                !evs.iter().any(|e| matches!(e, ProviderEvent::Error { .. })),
                "a successful EOF must not be an error: {evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert_eq!(*p.sent.lock().await, 1);

            let history = vec![user("one"), user("two")];
            let evs = run_turn(&p, &history).await;
            assert_eq!(super::tests::text_of(&evs), "leg2");
            assert_eq!(*p.sent.lock().await, 2);
            // The (empty) delivery still committed: the resume carries only
            // the undelivered turn (`two`, raw — the joined user text). (A
            // prompt is itself multi-line, so the log is compared whole.)
            let prompts = std::fs::read_to_string(&prompts_log).unwrap();
            assert_eq!(prompts, "User: one\ntwo\n");
        }

        #[tokio::test]
        async fn resume_not_found_in_app_server_session_lost_clears_the_thread() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(
                dir.path(),
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/resume"'*)
      printf '{"id":%s,"error":{"code":-32600,"message":"thread/resume failed: no rollout found for thread id 00000000 (code -32600)"}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"apple"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
  esac
done
"#,
            );
            let p = provider(bin, |s| s.transport = Transport::AppServer);
            // Turn 1 opens the link and records the thread.
            let _ = run_app_turn(&p, &[user("hi")]).await;
            assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));

            // The next leg hits the server's session-lost signature: the
            // recorded id is dropped (the next turn re-enters fresh — its
            // `thread/start` answers `tid-j` again) and the failure surfaces.
            let history = vec![
                user("hi"),
                Message::Assistant {
                    content: "apple".into(),
                    tool_calls: vec![],
                    reasoning_content: None,
                },
                user("again"),
            ];
            let evs = run_app_turn(&p, &history).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message }
                    if message.contains("session lost") && message.contains("no rollout found")),
                "{evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert!(p.resume_id.lock().await.is_none());
        }

        /// A matched refusal — codex answers `turn/start` with a JSON-RPC
        /// error — is a definitive no: no turn runs, the stream is queue-clean
        /// and the resident link (app-server's whole point) is kept and serves
        /// the next turn. The thread IS cleared (the turn never committed), so
        /// the next leg re-sends the full text via a fresh `thread/start`.
        #[tokio::test]
        async fn appserver_a_matched_refusal_keeps_the_link_and_the_next_turn_resends() {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("codex-stub.sh.spawns");
            // The first `turn/start` is answered with an error (the refusal);
            // later `turn/start`s complete. The refusal is keyed on a
            // persistent turn-count file (the link is kept, so no respawn
            // separates the legs — `$0.spawns` would only ever show 1). The
            // thread request is answered the same on every leg, so the
            // refusal clears only agent-cli's own recorded id (leg 2
            // re-enters with `thread/start`).
            let bin = stub_bin(
                dir.path(),
                r#"
echo $$ >> "$0.spawns"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      printf '%s\n' t >> "$0.turns"
      if [ "$(wc -l < "$0.turns" | tr -d ' ')" -eq 1 ]; then
        printf '{"id":%s,"error":{"code":-32600,"message":"turn/start failed: no such model"}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      else
        printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ok"}}'
        printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      fi
      ;;
  esac
done
"#,
            );
            let p = provider(bin, |s| s.transport = Transport::AppServer);
            let evs = run_app_turn(&p, &[user("hi")]).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message }
                    if message.contains("turn/start failed") && message.contains("no such model")),
                "{evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            // Not committed: the watermarks stay at zero and the thread id is
            // cleared for the next leg's re-send.
            assert!(p.resume_id.lock().await.is_none());
            assert_eq!(*p.sent.lock().await, 0);

            // Kept means kept: the SAME resident child serves the next turn
            // (no respawn — spawn count stays 1).
            let history = vec![user("hi"), user("again")];
            let evs = run_app_turn(&p, &history).await;
            assert_eq!(super::tests::text_of(&evs), "ok");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
            // The committed leg advanced the watermark to the history length.
            assert_eq!(*p.sent.lock().await, 2);
        }

        #[tokio::test]
        async fn appserver_identical_delta_chunks_repeat_and_completed_replays_stay_swallowed() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(
                dir.path(),
                r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      # The same chunk three times: dropping consecutive duplicates would
      # truncate the reply. The completed replays ride along — the deltas
      # already marked the item, and the second is a repeat reply, so
      # emitting either whole text again would duplicate the reply.
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
      printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"ap"}}}'
      printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"ap"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      ;;
  esac
done
"#,
            );
            let p = provider(bin, |s| s.transport = Transport::AppServer);
            let evs = run_app_turn(&p, &[user("hi")]).await;
            assert_eq!(super::tests::text_of(&evs), "apapap");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));
        }

        #[tokio::test]
        async fn appserver_an_out_of_order_answer_fails_the_turn_cleanly() {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("codex-stub.sh.spawns");
            // `turn/start` is answered for with the NEXT id — a protocol
            // violation that surfaces instead of misattributing answers. An
            // unresolvable wait (the answer could belong to any pending call)
            // drops the link like the timeout: the server-side state is
            // unknowable, so the child is killed and the thread cleared.
            let bin = stub_bin(
                dir.path(),
                r#"
echo $$ >> "$0.spawns"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
      if [ "$(wc -l < "$0.spawns" | tr -d ' ')" -ge 2 ]; then
        printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$id"
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ok"}}'
        printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      else
        printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' $((id+1))
      fi
      ;;
  esac
done
"#,
            );
            let p = provider(bin, |s| s.transport = Transport::AppServer);
            let evs = run_app_turn(&p, &[user("hi")]).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message }
                    if message.contains("out-of-order answer") && message.contains("turn/start failed")),
                "{evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert!(p.resume_id.lock().await.is_none());
            assert!(p.server.lock().await.is_none());
            assert_eq!(*p.sent.lock().await, 0);

            // The next turn respawns and completes on the fresh child; the
            // committed leg advances the watermark.
            let evs = run_app_turn(&p, &[user("again")]).await;
            assert_eq!(super::tests::text_of(&evs), "ok");
            assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
            assert_eq!(*p.sent.lock().await, 1);
        }

        #[tokio::test]
        async fn appserver_a_turn_start_timeout_drops_the_link_and_the_next_turn_respawns() {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("codex-stub.sh.spawns");
            // The first `turn/start` is never answered: the rpc deadline fires
            // while waiting for it and the turn fails. A wait without an answer
            // leaves the server-side state unknowable (the turn codex may have
            // accepted could still be running — an orphan whose late
            // notifications would pollute the *next* turn), so the link is
            // dropped (killing any orphan with it) and the thread cleared. The
            // next turn respawns (spawn count 2) and completes on the fresh
            // child.
            let bin = stub_bin(
                dir.path(),
                r#"
echo $$ >> "$0.spawns"
n=0
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      # The counter persists across children (`echo $$` in the shell is
      # per-child): leg 1 kills its child, so leg 2 counts via a file.
      printf '%s\n' t >> "$0.turns"
      if [ "$(wc -l < "$0.turns" | tr -d ' ')" -ge 2 ]; then
        printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"hel"}}'
        printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      fi
      ;;
    *'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
  esac
done
"#,
            );
            let p = provider(bin, |s| {
                s.transport = Transport::AppServer;
                s.turn_timeout = Duration::from_secs(1);
            });
            let evs = run_app_turn(&p, &[user("hi")]).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message }
                    if message.contains("turn/start failed")
                        && message.contains("timed out waiting for turn/start")),
                "{evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert!(p.resume_id.lock().await.is_none());
            // The link was dropped with the failed turn, and the watermarks
            // did not advance without a commit.
            assert!(p.server.lock().await.is_none());
            assert_eq!(*p.sent.lock().await, 0);

            // The next turn respawns (spawn count 2) and completes on the
            // fresh child, recording the thread from its answer.
            let evs = run_app_turn(&p, &[user("hi"), user("again")]).await;
            assert_eq!(super::tests::text_of(&evs), "aphel");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));
            // The committed leg advanced the watermark to the history length.
            assert_eq!(*p.sent.lock().await, 2);
            assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
        }

        #[tokio::test]
        async fn appserver_a_child_lost_before_the_turn_start_answer_surfaces_an_eof_error() {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("codex-stub.sh.spawns");
            // The first child answers the thread leg, then dies before answering
            // `turn/start`: the answer wait ends at EOF and must say so. The
            // corpse lingers in the slot; the next turn reaps it, respawns
            // (spawn count becomes 2) and the fresh child serves that turn to
            // completion. Keyed on the spawn log (2 lines = second child), not
            // the prompt text — the plan folds the system preamble into it.
            let bin = stub_bin(
                dir.path(),
                r#"
echo $$ >> "$0.spawns"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      if [ "$(wc -l < "$0.spawns" | tr -d ' ')" -ge 2 ]; then
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"hel"}}'
        printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
        printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      else
        exit 0 # first child dies without answering
      fi
      ;;
  esac
done
"#,
            );
            let p = provider(bin, |s| s.transport = Transport::AppServer);
            let evs = run_app_turn(&p, &[user("hi")]).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message }
                    if message.contains("turn/start failed") && message.contains("stdout EOF")),
                "{evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert!(p.resume_id.lock().await.is_none());

            // The dead link is gone for good, not kept: the next turn runs on a
            // fresh child (spawn count 2) and completes normally.
            let evs = run_app_turn(&p, &[user("again")]).await;
            assert_eq!(super::tests::text_of(&evs), "aphel");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));
            assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
        }

        #[tokio::test]
        async fn appserver_a_mid_turn_timeout_drops_the_link_and_clears_the_thread() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(
                dir.path(),
                r#"
echo $$ >> "$0.spawns"
n=0
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      n=$((n+1))
      printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      # Turn 1 completes; turn 2's answer is its last word — no notification
      # ever follows, so the turn can only end at the driver's deadline.
      if [ "$n" -eq 1 ]; then
        printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"apple"}}}'
        printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      fi
      ;;
  esac
done
"#,
            );
            let p = provider(bin, |s| {
                s.transport = Transport::AppServer;
                s.turn_timeout = Duration::from_secs(1);
            });
            // Turn 1 completes and records the thread.
            let evs = run_app_turn(&p, &[user("hi")]).await;
            assert_eq!(super::tests::text_of(&evs), "apple");
            assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));

            // Turn 2: the notifications never come — the mid-turn deadline
            // fires, the link is dropped (its child dies) and the thread is
            // cleared (its state is unknown), so nothing stale survives.
            let history = vec![
                user("hi"),
                Message::Assistant {
                    content: "apple".into(),
                    tool_calls: vec![],
                    reasoning_content: None,
                },
                user("again"),
            ];
            let evs = run_app_turn(&p, &history).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message }
                    if message.contains("turn timed out")
                        && message.contains("no terminal state within")),
                "{evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert!(p.resume_id.lock().await.is_none());
            assert!(p.server.lock().await.is_none());
        }

        #[tokio::test]
        async fn appserver_a_mid_turn_malformed_line_drops_the_link_and_the_next_turn_reopens() {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("codex-stub.sh.spawns");
            let bin = stub_bin(
                dir.path(),
                r#"
echo $$ >> "$0.spawns"
n=0
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      n=$((n+1))
      printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      # Turn 2 rides one unparsable line ahead of its notifications: a
      # diagnostics line on stdout corrupts the JSON stream.
      if [ "$n" -eq 2 ]; then
        printf '%s\n' 'this is not json'
      fi
      printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"apple"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      ;;
  esac
done
"#,
            );
            let p = provider(bin, |s| s.transport = Transport::AppServer);
            // Turn 1 completes and records the thread.
            let _ = run_app_turn(&p, &[user("hi")]).await;
            assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));

            // Turn 2: the unparsable line ends the stream — the link is
            // dropped, but the recorded thread survives (rollout files live
            // on disk, so the next link resumes this thread).
            let evs = run_app_turn(&p, &[user("hi"), user("again")]).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message }
                    if message.contains("unparsable line")),
                "{evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert!(p.server.lock().await.is_none());
            assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));

            // Turn 3 re-opens the link and completes normally.
            let history = vec![user("hi"), user("again"), user("still here")];
            let evs = run_app_turn(&p, &history).await;
            assert_eq!(super::tests::text_of(&evs), "apple");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
        }

        #[tokio::test]
        async fn appserver_a_mid_turn_eof_keeps_the_recorded_thread() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(
                dir.path(),
                r#"
echo $$ >> "$0.spawns"
n=0
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      n=$((n+1))
      printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      if [ "$n" -eq 2 ]; then
        # One delta, then the child is gone: stdout EOF kills the stream.
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
        exit 0
      fi
      printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"apple"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      ;;
  esac
done
"#,
            );
            let p = provider(bin, |s| s.transport = Transport::AppServer);
            // Turn 1 completes and records the thread.
            let _ = run_app_turn(&p, &[user("hi")]).await;
            assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));

            // Turn 2: one delta, then the link dies mid-turn.
            let evs = run_app_turn(&p, &[user("hi"), user("again")]).await;
            assert_eq!(super::tests::text_of(&evs), "ap");
            assert!(
                matches!(&evs[1], ProviderEvent::Error { message }
                    if message.contains("app-server link lost mid-turn")),
                "{evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            // The recorded thread survives the lost link: rollouts persist on
            // disk, so a respawned link resumes this thread.
            assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));
            assert!(p.server.lock().await.is_none());
        }

        // --- App-server scenarios -----------------------------------------------

        /// An app-server stand-in in the shapes of codex-cli 0.167.0. `cases` are
        /// `case` arms tried before the ordinary behaviour, which is one text
        /// `ok<n>` per turn. Turns are numbered `t1`, `t2`, … per child. Every
        /// line received goes to `<stub>.log`, every start to `<stub>.spawns`.
        fn scenario(dir: &Path, cases: &str) -> PathBuf {
            let head = r#"
echo "$@" >> "$0.spawns"
n=0
say() { printf '%s\n' "$1"; }
started() { say '{"id":'$id',"result":{"turn":{"id":"t'$n'","status":"inProgress"}}}'; }
text() { say '{"method":"item/agentMessage/delta","params":{"threadId":"tid-j","turnId":"t'$1'","itemId":"m'$1'","delta":"'$2'"}}'; }
call() { say '{"id":'$1',"method":"item/tool/call","params":{"threadId":"tid-j","turnId":"t'$2'","callId":"c'$1'","namespace":"agent_cli","tool":"'$3'","arguments":{"n":'$1'}}}'; }
ended() { say '{"method":"turn/completed","params":{"threadId":"tid-j","turn":{"id":"t'$1'","status":"'$2'","error":'"${3:-null}"'}}}'; }
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$0.log"
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$line" in *'"method":"turn/start"'*) n=$((n+1));; esac
  case "$line" in
"#;
            let tail = r#"
    *'"method":"initialize"'*) say '{"id":'$id',"result":{}}' ;;
    *'"method":"thread/'*) say '{"id":'$id',"result":{"thread":{"id":"tid-j"}}}' ;;
    *'"method":"turn/start"'*) started; text $n ok$n; ended $n completed ;;
  esac
done
"#;
            stub_bin(dir, &format!("{head}{cases}{tail}"))
        }

        /// What the stand-in received, in order.
        fn received(dir: &Path) -> Vec<Value> {
            std::fs::read_to_string(dir.join("codex-stub.sh.log"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        fn received_of(dir: &Path, method: &str) -> Vec<Value> {
            let mut all = received(dir);
            all.retain(|m| m["method"] == method);
            all
        }

        fn prompts(dir: &Path) -> Vec<String> {
            received_of(dir, "turn/start")
                .iter()
                .map(|m| m["params"]["input"][0]["text"].as_str().unwrap().into())
                .collect()
        }

        fn spawns(dir: &Path) -> usize {
            std::fs::read_to_string(dir.join("codex-stub.sh.spawns"))
                .unwrap()
                .lines()
                .count()
        }

        fn errors_of(evs: &[ProviderEvent]) -> Vec<String> {
            evs.iter()
                .filter_map(|e| match e {
                    ProviderEvent::Error { message } => Some(message.clone()),
                    _ => None,
                })
                .collect()
        }

        fn assert_answered(evs: &[ProviderEvent], text: &str) {
            assert_eq!(super::tests::text_of(evs), text, "{evs:?}");
            assert!(errors_of(evs).is_empty(), "{evs:?}");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        }

        fn app_server(dir: &Path, cases: &str) -> CodexCodeProvider {
            provider(scenario(dir, cases), |s| s.transport = Transport::AppServer)
        }

        #[tokio::test]
        async fn appserver_requests_carry_what_the_settings_say() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(dir.path(), "");
            assert!(p.capabilities().streaming);
            assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
            assert_answered(&run_app_turn(&p, &[user("a"), user("b")]).await, "ok2");

            let init = &received_of(dir.path(), "initialize")[0]["params"];
            assert_eq!(init["clientInfo"]["name"], "agent-cli");
            assert!(init.get("capabilities").is_none(), "{init}");
            assert_eq!(received_of(dir.path(), "initialized").len(), 1);
            let start = &received_of(dir.path(), "thread/start")[0]["params"];
            assert_eq!(start["approvalPolicy"], "never");
            assert_eq!(start["sandbox"], "workspace-write");
            assert!(start.get("runtimeWorkspaceRoots").is_none(), "{start}");
            let resume = &received_of(dir.path(), "thread/resume")[0]["params"];
            assert_eq!(resume["threadId"], "tid-j");
            assert_eq!(resume["approvalPolicy"], "never");
            assert_eq!(resume["excludeTurns"], true);
            assert_eq!(prompts(dir.path()), ["User: a", "b"]);
            assert_eq!(spawns(dir.path()), 1);

            // `add_dir` needs the experimental part of the protocol, and
            // `extra_args` go on the command line.
            let dir = tempfile::tempdir().unwrap();
            let p = provider(scenario(dir.path(), ""), |s| {
                s.transport = Transport::AppServer;
                s.add_dir = vec!["/abs".into()];
                s.extra_args = vec!["-c".into(), "a=b".into()];
            });
            assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
            let init = &received_of(dir.path(), "initialize")[0]["params"];
            assert_eq!(init["capabilities"]["experimentalApi"], true);
            let start = &received_of(dir.path(), "thread/start")[0]["params"];
            assert_eq!(start["runtimeWorkspaceRoots"][1], "/abs");
            let argv = std::fs::read_to_string(dir.path().join("codex-stub.sh.spawns")).unwrap();
            assert_eq!(argv.trim(), "app-server --listen stdio:// -c a=b");
        }

        /// A failed turn says so twice, with `error` and with `turn/completed`.
        /// It is one error, and nothing of it is left to end the next turn.
        #[tokio::test]
        async fn appserver_a_failed_turn_ends_once_and_the_next_one_is_whole() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*FAIL*)
      started
      say '{"method":"error","params":{"threadId":"tid-j","turnId":"t'$n'","willRetry":false,"error":{"message":"no quota"}}}'
      ended $n failed '{"message":"no quota"}' ;;
"#,
            );
            let evs = run_app_turn(&p, &[user("FAIL")]).await;
            let errors = errors_of(&evs);
            assert_eq!(errors.len(), 1, "{evs:?}");
            assert!(errors[0].contains("no quota"), "{evs:?}");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            for turn in 2..4 {
                let evs =
                    run_app_turn(&p, &[user("a"), user("b"), user("c"), user("d")][..turn]).await;
                assert_answered(&evs, &format!("ok{turn}"));
            }
            assert_eq!(spawns(dir.path()), 1);
        }

        #[tokio::test]
        async fn appserver_messages_of_other_turns_and_threads_are_ignored() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"thread/start"'*)
      ended 1 completed
      say '{"id":'$id',"result":{"thread":{"id":"tid-j"}}}' ;;
    *'"method":"turn/start"'*)
      text 0 old
      ended 0 completed
      started
      say '{"method":"item/agentMessage/delta","params":{"threadId":"other","turnId":"t1","itemId":"x","delta":"foreign"}}'
      say '{"method":"error","params":{"threadId":"other","turnId":"t9","willRetry":false,"error":{"message":"foreign"}}}'
      say '{"method":"turn/completed","params":{"threadId":"other","turn":{"id":"t9","status":"failed"}}}'
      ended 0 failed
      text 1 mine
      ended 1 completed ;;
"#,
            );
            assert_answered(&run_app_turn(&p, &[user("a")]).await, "mine");
        }

        #[tokio::test]
        async fn appserver_an_announced_retry_does_not_fail_the_turn() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*)
      started
      say '{"method":"error","params":{"threadId":"tid-j","turnId":"t1","willRetry":true,"error":{"message":"Reconnecting"}}}'
      say '{"method":"warning","params":{"threadId":"tid-j","message":"slow"}}'
      text 1 fine
      ended 1 completed ;;
"#,
            );
            assert_answered(&run_app_turn(&p, &[user("a")]).await, "fine");
        }

        /// The late answer dies with the link; it would otherwise shift every
        /// later answer by one.
        #[tokio::test]
        async fn appserver_a_thread_start_timeout_drops_the_link() {
            let dir = tempfile::tempdir().unwrap();
            let bin = scenario(
                dir.path(),
                r#"
    *'"method":"thread/start"'*)
      [ "$(wc -l < "$0.spawns")" -eq 1 ] && sleep 3
      say '{"id":'$id',"result":{"thread":{"id":"tid-j"}}}' ;;
"#,
            );
            let p = provider(bin, |s| {
                s.transport = Transport::AppServer;
                s.turn_timeout = Duration::from_secs(2);
            });
            let evs = run_app_turn(&p, &[user("a")]).await;
            assert!(errors_of(&evs)[0].contains("timed out waiting for thread/start"));
            assert!(p.server.lock().await.is_none());
            assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
            assert_eq!(spawns(dir.path()), 2);
        }

        /// Dropping the stream is how the agent cancels.
        #[tokio::test]
        async fn appserver_a_cancelled_turn_is_interrupted_and_the_next_one_is_separate() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*SLOW*) started; text $n begun ;;
    *'"method":"turn/interrupt"'*)
      text $n late
      say '{"id":'$id',"result":{}}'
      ended $n interrupted ;;
"#,
            );
            assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
            {
                let history = [user("a"), user("SLOW")];
                let mut stream = open(&p, &history, &[]).await;
                let first = stream.next().await;
                assert!(matches!(first, Some(ProviderEvent::Text { delta }) if delta == "begun"));
            }
            let history = [user("a"), user("SLOW"), user("c")];
            assert_answered(&run_app_turn(&p, &history).await, "ok3");
            let stop = received_of(dir.path(), "turn/interrupt");
            assert_eq!(stop.len(), 1);
            assert_eq!(stop[0]["params"], json!({"threadId":"tid-j","turnId":"t2"}));
            // The same child, the same thread, and only the new text.
            assert_eq!(spawns(dir.path()), 1);
            assert_eq!(prompts(dir.path()), ["User: a", "SLOW", "c"]);
        }

        #[tokio::test]
        async fn appserver_a_cancelled_turn_that_does_not_end_costs_the_link() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*SLOW*) started; text $n begun ;;
    *'"method":"turn/interrupt"'*) say '{"id":'$id',"result":{}}' ;;
"#,
            );
            {
                let history = [user("SLOW")];
                let mut stream = open(&p, &history, &[]).await;
                assert!(stream.next().await.is_some());
            }
            assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
            assert_eq!(received_of(dir.path(), "turn/interrupt").len(), 1);
            assert_eq!(spawns(dir.path()), 2);
        }

        /// Without the turn's id nothing can be stopped, so the child goes.
        #[tokio::test]
        async fn appserver_a_cancel_before_the_turn_start_answer_drops_the_link() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(dir.path(), r#"    *'"method":"turn/start"'*SLOW*) ;;"#);
            {
                let history = [user("SLOW")];
                let mut stream = open(&p, &history, &[]).await;
                let sent = async {
                    while received_of(dir.path(), "turn/start").is_empty() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                };
                tokio::select! {
                    ev = stream.next() => panic!("{ev:?}"),
                    _ = sent => {}
                }
            }
            assert!(p.server.lock().await.is_none());
            assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
        }

        /// Every request is answered under its own id, whose numbering overlaps
        /// ours, and shows as a line of the answer, not as an error.
        #[tokio::test]
        async fn appserver_server_requests_are_refused_and_the_turn_goes_on() {
            let dir = tempfile::tempdir().unwrap();
            let methods = [
                "item/commandExecution/requestApproval",
                "item/fileChange/requestApproval",
                "item/permissions/requestApproval",
                "item/tool/requestUserInput",
                "mcpServer/elicitation/request",
                "item/tool/call",
                "applyPatchApproval",
                "execCommandApproval",
                "item/new/thing",
            ];
            let mut cases =
                String::from("    *'\"method\":\"turn/start\"'*)\n started\n text 1 before\n");
            for (id, method) in methods.iter().enumerate() {
                // Waits for the answer before it goes on, as codex does.
                cases.push_str(&format!(
                    "say '{{\"id\":{id},\"method\":\"{method}\",\"params\":{{\"threadId\":\"tid-j\"}}}}'\n\
                     IFS= read -r line; printf '%s\\n' \"$line\" >> \"$0.log\"\n"
                ));
            }
            cases.push_str("text 1 after\n ended 1 completed ;;\n");
            let p = app_server(dir.path(), &cases);
            let evs = run_app_turn(&p, &[user("a")]).await;
            assert!(errors_of(&evs).is_empty(), "{evs:?}");
            let text = super::tests::text_of(&evs);
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines.len(), methods.len() + 2, "{text}");
            assert_eq!((lines[0], lines[lines.len() - 1]), ("before", "after"));
            assert!(lines[1..=8].iter().all(|l| l.contains("refused")), "{text}");
            assert!(lines[9].contains("item/new/thing"), "{text}");

            let answers: Vec<Value> = received(dir.path())
                .into_iter()
                .filter(|m| m.get("method").is_none())
                .collect();
            assert_eq!(answers.len(), methods.len());
            for (id, (answer, method)) in answers.iter().zip(methods).enumerate() {
                assert_eq!(answer["id"], id);
                match refusal(method, &Value::Null).0 {
                    Ok(result) => assert_eq!(answer["result"], result, "{method}"),
                    Err(error) => assert_eq!(answer["error"], error, "{method}"),
                }
            }
        }

        #[tokio::test]
        async fn appserver_a_request_during_thread_start_is_answered() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"thread/start"'*)
      say '{"id":"q-1","method":"mcpServer/elicitation/request","params":{"message":"sign in"}}'
      IFS= read -r answer; printf '%s\n' "$answer" >> "$0.log"
      say '{"id":'$id',"result":{"thread":{"id":"tid-j"}}}' ;;
"#,
            );
            let evs = run_app_turn(&p, &[user("a")]).await;
            assert!(errors_of(&evs).is_empty(), "{evs:?}");
            let text = super::tests::text_of(&evs);
            assert!(
                text.contains("sign in") && text.ends_with("\nok1"),
                "{text}"
            );
            let answer = received(dir.path())
                .into_iter()
                .find(|m| m["id"] == "q-1")
                .unwrap();
            assert_eq!(answer["result"]["action"], "decline");
        }

        #[tokio::test]
        async fn appserver_an_unknown_method_or_a_failed_start_names_the_way_back() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"thread/start"'*)
      say '{"id":'$id',"error":{"code":-32600,"message":"Invalid request: unknown variant `thread/start`, expected one of `initialize`"}}' ;;
"#,
            );
            let errors = errors_of(&run_app_turn(&p, &[user("a")]).await);
            assert!(
                errors[0].contains("does not know thread/start"),
                "{errors:?}"
            );
            assert!(errors[0].contains("transport = \"items\""), "{errors:?}");
            // The mode is not changed behind the user's back.
            assert_eq!(p.settings.transport, Transport::AppServer);

            // A bad value of a parameter reads alike and is something else.
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"thread/start"'*)
      say '{"id":'$id',"error":{"code":-32600,"message":"Invalid request: unknown variant `bogus`, expected one of `read-only`"}}' ;;
"#,
            );
            let errors = errors_of(&run_app_turn(&p, &[user("a")]).await);
            assert!(errors[0].contains("bogus"), "{errors:?}");
            assert!(!errors[0].contains("way back"), "{errors:?}");

            // A codex without the subcommand.
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(dir.path(), "echo 'unrecognized subcommand' >&2\nexit 2");
            let p = provider(bin, |s| {
                s.transport = Transport::AppServer;
                s.app_server = true;
            });
            let errors = errors_of(&run_app_turn(&p, &[user("a")]).await);
            assert!(errors[0].contains("could not be started"), "{errors:?}");
            assert!(errors[0].contains("unrecognized subcommand"), "{errors:?}");
            assert!(
                errors[0].contains("transport = \"items\" and remove app_server = true"),
                "{errors:?}"
            );
        }

        /// `turn/start` has words of its own for a thread that is gone.
        #[tokio::test]
        async fn appserver_a_thread_lost_at_turn_start_is_started_anew() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*LOST*)
      say '{"id":'$id',"error":{"code":-32600,"message":"thread not found: tid-j"}}' ;;
"#,
            );
            assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
            let history = [user("a"), user("LOST")];
            let errors = errors_of(&run_app_turn(&p, &history).await);
            assert!(errors[0].contains("session lost"), "{errors:?}");
            assert_answered(&run_app_turn(&p, &[user("a"), user("b")]).await, "ok3");
            assert_eq!(received_of(dir.path(), "thread/start").len(), 2);
            assert_eq!(prompts(dir.path())[2], "User: a\n\nUser: b");
        }

        /// `/clear`: the next prompt opens a new thread on a new child.
        #[tokio::test]
        async fn appserver_a_reset_starts_a_new_conversation() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(dir.path(), "");
            assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
            p.reset_conversation().await;
            assert!(p.resume_id.lock().await.is_none());
            assert!(p.server.lock().await.is_none());
            assert_eq!(*p.sent.lock().await, 0);
            assert_answered(&run_app_turn(&p, &[user("new")]).await, "ok1");
            assert_eq!(received_of(dir.path(), "thread/start").len(), 2);
            assert!(received_of(dir.path(), "thread/resume").is_empty());
            assert_eq!(prompts(dir.path()), ["User: a", "User: new"]);
            assert_eq!(spawns(dir.path()), 2);
        }

        /// A history shorter than what was sent has nothing new for the thread:
        /// the conversation is sent whole to a new one, never an empty text.
        #[tokio::test]
        async fn an_empty_prompt_is_never_sent() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(dir.path(), "");
            assert_answered(&run_app_turn(&p, &[user("a"), user("b")]).await, "ok1");
            assert_answered(&run_app_turn(&p, &[user("new")]).await, "ok2");
            assert_eq!(prompts(dir.path())[1], "User: new");
            assert_eq!(received_of(dir.path(), "thread/start").len(), 2);

            let evs = run_app_turn(&p, &[]).await;
            assert!(errors_of(&evs)[0].contains("nothing to send"), "{evs:?}");
            assert_eq!(prompts(dir.path()).len(), 2);
        }

        #[tokio::test]
        async fn messages_of_one_turn_do_not_run_together() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*)
      started
      text 1 Hel; text 1 lo
      say '{"method":"item/completed","params":{"threadId":"tid-j","turnId":"t1","item":{"id":"m1","type":"agentMessage","text":"Hello"}}}'
      say '{"method":"item/completed","params":{"threadId":"tid-j","turnId":"t1","item":{"id":"m2","type":"agentMessage","text":"FINAL"}}}'
      ended 1 completed ;;
"#,
            );
            assert_answered(&run_app_turn(&p, &[user("a")]).await, "Hello\n\nFINAL");

            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(
                dir.path(),
                r#"cat > /dev/null
printf '%s\n' '{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"Hello"}}'
printf '%s\n' '{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"FINAL"}}'"#,
            );
            let p = provider(bin, |_| {});
            assert_answered(&run_turn(&p, &[user("a")]).await, "Hello\n\nFINAL");
        }

        // --- Tools of agent-cli -------------------------------------------------

        fn specs(names: &[&str]) -> Vec<ToolSpec> {
            names
                .iter()
                .map(|name| ToolSpec {
                    name: name.to_string(),
                    description: format!("Does {name}."),
                    schema: json!({ "type": "object" }),
                })
                .collect()
        }

        fn agent_specs() -> Vec<ToolSpec> {
            specs(&["bash", "list_agents", "send_to", "stop_agent"])
        }

        /// The stream of a turn with tools. The first turn of a test also takes
        /// the fixture's ETXTBSY race.
        async fn open<'a>(
            p: &'a CodexCodeProvider,
            messages: &[Message],
            tools: &[ToolSpec],
        ) -> EventStream<'a> {
            for _ in 0..50 {
                match p.complete_stream(messages, tools).await {
                    Ok(stream) => return stream,
                    Err(e) if e.to_string().contains("Text file busy") => {}
                    Err(e) => panic!("{e}"),
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("stub stayed busy");
        }

        async fn within<T>(what: impl Future<Output = T>) -> T {
            tokio::time::timeout(Duration::from_secs(20), what)
                .await
                .expect("it happens in time")
        }

        type Reply = oneshot::Sender<HostedResult>;

        /// The next event, which has to be a call: its name, `n` of its
        /// arguments and where the result goes.
        async fn next_call(stream: &mut EventStream<'_>) -> (String, u64, Reply) {
            match within(stream.next()).await {
                Some(ProviderEvent::HostedCall { name, args, reply }) => {
                    (name, args["n"].as_u64().unwrap(), reply)
                }
                other => panic!("expected a call, got {other:?}"),
            }
        }

        async fn next_text(stream: &mut EventStream<'_>) -> String {
            match within(stream.next()).await {
                Some(ProviderEvent::Text { delta }) => delta,
                other => panic!("expected text, got {other:?}"),
            }
        }

        fn result(text: &str) -> HostedResult {
            HostedResult {
                content: text.into(),
                is_error: false,
            }
        }

        /// The answers the stand-in got, by request id, in their order.
        fn answers(dir: &Path) -> Vec<(u64, Value)> {
            received(dir)
                .into_iter()
                .filter(|m| m.get("method").is_none())
                .map(|m| (m["id"].as_u64().unwrap(), m["result"].clone()))
                .collect()
        }

        fn failed(answer: &Value) -> bool {
            answer["success"] == false
        }

        #[tokio::test]
        async fn a_tool_call_is_run_by_agent_cli_and_answered_once() {
            let dir = tempfile::tempdir().unwrap();
            // The call can overtake the answer to the `turn/start`.
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*CALL*) text $n before; call 70 $n send_to; started ;;
    *'"id":70,'*'"result"'*) text $n after; ended $n completed ;;
"#,
            );
            assert!(p.capabilities().tool_use);
            let tools = agent_specs();
            let mut stream = open(&p, &[user("CALL")], &tools).await;
            assert_eq!(next_text(&mut stream).await, "before");
            let (name, n, reply) = next_call(&mut stream).await;
            assert_eq!((name.as_str(), n), ("send_to", 70));
            reply.send(result("届いた \"ok\"\n2")).unwrap();
            assert_answered(&within(drain(&mut stream)).await, "after");
            drop(stream);
            let mut stream = open(&p, &[user("CALL"), user("b")], &tools).await;
            assert_answered(&within(drain(&mut stream)).await, "ok2");

            assert_eq!(
                answers(dir.path()),
                [(70, codex_result("届いた \"ok\"\n2", false))]
            );
            let init = &received_of(dir.path(), "initialize")[0]["params"];
            assert_eq!(init["capabilities"]["experimentalApi"], true);
            let start = received_of(dir.path(), "thread/start");
            assert_eq!(start.len(), 1);
            let offered = &start[0]["params"]["dynamicTools"][0];
            assert_eq!(offered["name"], "agent_cli");
            let names: Vec<&Value> = offered["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| &t["name"])
                .collect();
            assert_eq!(names, ["list_agents", "send_to", "stop_agent"]);
            let resume = &received_of(dir.path(), "thread/resume")[0]["params"];
            assert!(resume.get("dynamicTools").is_none(), "{resume}");
            assert_eq!(prompts(dir.path())[1], "b");
        }

        /// While a call waits, text, a further call and another request pass it,
        /// and the calls are answered in the order their results come.
        #[tokio::test]
        async fn a_waiting_call_holds_nothing_up() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*)
      started; call 70 1 send_to; text 1 on; call 71 1 list_agents
      say '{"id":72,"method":"item/tool/requestUserInput","params":{"threadId":"tid-j"}}' ;;
    *'"id":72,'*) text 1 asked ;;
    *'"id":71,'*) text 1 second ;;
    *'"id":70,'*) text 1 first; ended 1 completed ;;
"#,
            );
            let mut stream = open(&p, &[user("a")], &agent_specs()).await;
            let (_, first, reply1) = next_call(&mut stream).await;
            assert_eq!(next_text(&mut stream).await, "on");
            let (_, second, reply2) = next_call(&mut stream).await;
            assert_eq!((first, second), (70, 71));
            assert!(next_text(&mut stream).await.contains("refused"));
            assert_eq!(next_text(&mut stream).await, "asked");
            reply2.send(result("two")).unwrap();
            assert_eq!(next_text(&mut stream).await, "second");
            reply1.send(result("one")).unwrap();
            assert_answered(&within(drain(&mut stream)).await, "first");
            let ids: Vec<u64> = answers(dir.path()).iter().map(|a| a.0).collect();
            assert_eq!(ids, [72, 71, 70]);
        }

        /// A repeated request runs nothing, neither while the first one is open
        /// nor after its answer, and gets one of its own only then.
        #[tokio::test]
        async fn a_repeated_call_runs_once() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*) started; call 70 1 send_to; call 70 1 send_to; text 1 on ;;
    *'"id":70,'*'"success":true'*) call 70 1 send_to ;;
    *'"id":70,'*) text 1 refused; ended 1 completed ;;
"#,
            );
            let mut stream = open(&p, &[user("a")], &agent_specs()).await;
            let (_, _, reply) = next_call(&mut stream).await;
            assert_eq!(next_text(&mut stream).await, "on");
            reply.send(result("one")).unwrap();
            assert_answered(&within(drain(&mut stream)).await, "refused");
            assert_eq!(
                answers(dir.path()),
                [
                    (70, codex_result("one", false)),
                    (70, codex_result(REPEATED, true))
                ]
            );
        }

        /// The consumer may ignore the event; the turn goes on with an error.
        #[tokio::test]
        async fn a_call_nobody_takes_is_answered_with_an_error() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*) started; call 70 1 send_to ;;
    *'"id":70,'*) text 1 on; ended 1 completed ;;
"#,
            );
            let mut stream = open(&p, &[user("a")], &agent_specs()).await;
            drop(next_call(&mut stream).await);
            assert_answered(&within(drain(&mut stream)).await, "on");
            let answers = answers(dir.path());
            assert_eq!(answers, [(70, codex_result(NO_RESULT, true))]);
        }

        #[tokio::test]
        async fn a_call_of_another_turn_or_tool_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let cases = r#"
    *'"method":"thread/start"'*)
      call 60 1 send_to
      say '{"id":'$id',"result":{"thread":{"id":"tid-j"}}}' ;;
    *'"method":"turn/start"'*)
      started; call 70 9 send_to; call 71 1 bash
      say '{"id":72,"method":"item/tool/call","params":{"threadId":"tid-j","turnId":"t1","namespace":"x","tool":"send_to","arguments":{}}}'
      say '{"id":73,"method":"item/tool/call","params":{"threadId":"sub","turnId":"t1","namespace":"agent_cli","tool":"send_to","arguments":{}}}' ;;
    *'"id":73,'*) text 1 on; ended 1 completed ;;
"#;
            let p = app_server(dir.path(), cases);
            let mut stream = open(&p, &[user("a")], &agent_specs()).await;
            let evs = within(drain(&mut stream)).await;
            assert!(errors_of(&evs).is_empty(), "{evs:?}");
            let text = super::tests::text_of(&evs);
            assert_eq!(text.matches("refused: codex asked for a tool").count(), 5);
            assert!(text.ends_with("\non"), "{text}");
            let answers = answers(dir.path());
            assert_eq!(answers.len(), 5);
            assert!(answers.iter().all(|(_, a)| failed(a)), "{answers:?}");
            assert_eq!(answers[2].0, 71);
            assert!(answers[2].1.to_string().contains("bash"), "{answers:?}");

            // Nothing offered: refused as ever.
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(dir.path(), cases);
            let evs = run_app_turn(&p, &[user("a")]).await;
            assert!(evs
                .iter()
                .all(|e| !matches!(e, ProviderEvent::HostedCall { .. })));
        }

        #[tokio::test]
        async fn the_time_limit_stands_still_while_a_call_is_open() {
            let dir = tempfile::tempdir().unwrap();
            let bin = scenario(
                dir.path(),
                r#"
    *'"method":"turn/start"'*) started; call 70 $n send_to; call 71 $n send_to ;;
    *'"id":71,'*) [ $n -eq 1 ] && ended 1 completed ;;
"#,
            );
            let p = provider(bin, |s| {
                s.transport = Transport::AppServer;
                s.turn_timeout = Duration::from_secs(1);
            });
            let tools = agent_specs();
            let mut stream = open(&p, &[user("a")], &tools).await;
            let one = next_call(&mut stream).await.2;
            let two = next_call(&mut stream).await.2;
            let wait = |ms| tokio::time::sleep(Duration::from_millis(ms));
            tokio::select! {
                ev = stream.next() => panic!("{ev:?}"),
                _ = wait(1300) => {}
            }
            // One of the two is still open.
            one.send(result("1")).unwrap();
            tokio::select! {
                ev = stream.next() => panic!("{ev:?}"),
                _ = wait(1300) => {}
            }
            two.send(result("2")).unwrap();
            assert_answered(&within(drain(&mut stream)).await, "");
            drop(stream);

            // Afterwards the rest of the time runs, and no more than that.
            let mut stream = open(&p, &[user("a"), user("b")], &tools).await;
            let one = next_call(&mut stream).await.2;
            let two = next_call(&mut stream).await.2;
            tokio::select! {
                ev = stream.next() => panic!("{ev:?}"),
                _ = wait(1300) => {}
            }
            one.send(result("1")).unwrap();
            two.send(result("2")).unwrap();
            let since = Instant::now();
            let evs = within(drain(&mut stream)).await;
            assert!(errors_of(&evs)[0].contains("turn timed out"), "{evs:?}");
            assert!(since.elapsed() < Duration::from_millis(1500));
        }

        /// Cancelled with a call open, one unseen and one that comes while the
        /// turn is stopped: each is answered with an error.
        #[tokio::test]
        async fn a_cancelled_turn_answers_its_calls_and_the_next_one_is_clean() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*CALL*) started; call 70 $n send_to; call 71 $n send_to ;;
    *'"method":"turn/interrupt"'*)
      call 72 $n send_to; text $n late
      say '{"id":'$id',"result":{}}'; ended $n interrupted ;;
"#,
            );
            let tools = agent_specs();
            let mut stream = open(&p, &[user("CALL")], &tools).await;
            let reply = next_call(&mut stream).await.2;
            drop(stream);
            assert!(reply.is_closed());

            // Nothing of the first turn was recorded, so it is all sent again.
            let mut stream = open(&p, &[user("CALL"), user("b")], &tools).await;
            assert!(matches!(
                within(stream.next()).await,
                Some(ProviderEvent::HostedCall { .. })
            ));
            drop(stream);
            let mut stream = open(&p, &[user("c")], &tools).await;
            assert_answered(&within(drain(&mut stream)).await, "ok3");
            assert_eq!(spawns(dir.path()), 1);
            let answers = answers(dir.path());
            let mut ids: Vec<u64> = answers.iter().map(|a| a.0).collect();
            ids.sort();
            assert_eq!(ids, [70, 70, 71, 71, 72, 72]);
            assert!(answers.iter().all(|(_, a)| failed(a)), "{answers:?}");
            // The turn is stopped before the errors could make it go on.
            let first = received(dir.path())
                .into_iter()
                .position(|m| m.get("method").is_none());
            let stop = received(dir.path())
                .into_iter()
                .position(|m| m["method"] == "turn/interrupt");
            assert!(stop < first);
        }

        #[tokio::test]
        async fn the_end_of_the_turn_or_of_the_child_withdraws_open_calls() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*END*) started; call 70 $n send_to; ended $n completed ;;
    *'"method":"turn/start"'*DIE*) started; call 70 $n send_to; echo last words >&2; exit 3 ;;
"#,
            );
            let tools = agent_specs();
            let mut stream = open(&p, &[user("END")], &tools).await;
            let reply = next_call(&mut stream).await.2;
            assert_answered(&within(drain(&mut stream)).await, "");
            assert!(reply.is_closed());
            drop(stream);

            let history = [user("END"), user("DIE")];
            let mut stream = open(&p, &history, &tools).await;
            let reply = next_call(&mut stream).await.2;
            let evs = within(drain(&mut stream)).await;
            assert!(reply.is_closed());
            let errors = errors_of(&evs);
            assert!(errors[0].contains("link lost mid-turn"), "{errors:?}");
            assert!(errors[0].contains("last words"), "{errors:?}");
            drop(stream);

            let history = [user("END"), user("DIE"), user("b")];
            let mut stream = open(&p, &history, &tools).await;
            assert_answered(&within(drain(&mut stream)).await, "ok1");
            let answers = answers(dir.path());
            assert_eq!(answers, [(70, codex_result(TURN_OVER, true))]);
        }

        /// Codex says so when it no longer waits for a request.
        #[tokio::test]
        async fn a_call_codex_gives_up_is_withdrawn() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*)
      started; call 70 1 send_to
      say '{"method":"serverRequest/resolved","params":{"threadId":"tid-j","requestId":70}}'
      text 1 on; ended 1 completed ;;
"#,
            );
            let mut stream = open(&p, &[user("a")], &agent_specs()).await;
            let reply = next_call(&mut stream).await.2;
            assert_eq!(next_text(&mut stream).await, "on");
            assert!(reply.is_closed());
            assert_answered(&within(drain(&mut stream)).await, "");
            assert!(answers(dir.path()).is_empty());
        }

        /// The server writes more than the pipe holds and reads only then.
        #[tokio::test]
        async fn a_large_answer_and_a_busy_server_do_not_block_each_other() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"turn/start"'*)
      started; call 70 1 send_to; sleep 0.3
      pad=$(head -c 2000 /dev/zero | tr '\0' x); i=0
      while [ $i -lt 200 ]; do text 1 $pad; i=$((i+1)); done ;;
    *'"id":70,'*) ended 1 completed ;;
"#,
            );
            let mut stream = open(&p, &[user("a")], &agent_specs()).await;
            let reply = next_call(&mut stream).await.2;
            let large = "y".repeat(300_000);
            reply.send(result(&large)).unwrap();
            let evs = within(drain(&mut stream)).await;
            assert!(errors_of(&evs).is_empty(), "{evs:?}");
            assert_eq!(super::tests::text_of(&evs).len(), 400_000);
            assert!(answers(dir.path()) == [(70, codex_result(&large, false))]);
        }

        /// The list belongs to the thread: another one needs another thread,
        /// a new child does not.
        #[tokio::test]
        async fn a_changed_offer_starts_a_new_thread_and_a_new_child_does_not() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(dir.path(), "");
            let history = [user("a"), user("b"), user("c"), user("d")];
            let turn = |n: usize, tools: Vec<ToolSpec>| {
                let (p, history) = (&p, &history[..n]);
                async move {
                    let mut stream = open(p, history, &tools).await;
                    let evs = within(drain(&mut stream)).await;
                    assert!(errors_of(&evs).is_empty(), "{evs:?}");
                }
            };
            turn(1, agent_specs()).await;
            if let Some(server) = p.server.lock().await.as_mut() {
                server.child.kill().await.unwrap();
            }
            // A tool that is not offered makes no difference.
            turn(2, specs(&["send_to", "stop_agent", "list_agents", "read"])).await;
            assert_eq!(spawns(dir.path()), 2);
            assert_eq!(received_of(dir.path(), "thread/start").len(), 1);
            turn(3, specs(&["send_to"])).await;
            turn(4, specs(&["send_to"])).await;
            let starts = received_of(dir.path(), "thread/start");
            assert_eq!(starts.len(), 2);
            let offered = &starts[1]["params"]["dynamicTools"][0]["tools"];
            assert_eq!(offered.as_array().unwrap().len(), 1);
            assert_eq!(
                prompts(dir.path()),
                ["User: a", "b", "User: a\n\nUser: b\n\nUser: c", "d"]
            );
            assert_eq!(spawns(dir.path()), 2);
        }

        /// The request that condenses the history has no tools and a system
        /// text of its own. The conversation goes on whole, with its tools.
        #[tokio::test]
        async fn a_compaction_offers_nothing_and_loses_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let p = provider(scenario(dir.path(), ""), |s| {
                s.transport = Transport::AppServer;
                s.agent_tools = args(&["bash", "nonsense"]);
            });
            let system = |text: &str| Message::System {
                content: text.into(),
            };
            let tools = agent_specs();
            let summarize = [system("condense"), user("old")];
            // As the first request, it starts a child that cannot take tools.
            for (history, tools) in [
                (&summarize[..], &[][..]),
                (&[system("p"), user("a")], &tools),
                (&[system("p"), user("a"), user("b")], &tools),
                (&summarize, &[]),
                (&[system("p"), system("sum"), user("c")], &tools),
                (&[system("p"), system("sum"), user("c"), user("d")], &tools),
            ] {
                let mut stream = open(&p, history, tools).await;
                let evs = within(drain(&mut stream)).await;
                assert!(errors_of(&evs).is_empty(), "{evs:?}");
            }
            assert_eq!(
                prompts(dir.path()),
                [
                    "condense\n\nUser: old",
                    "p\n\nUser: a",
                    "b",
                    "condense\n\nUser: old",
                    "p\nsum\n\nUser: c",
                    "d"
                ]
            );
            let offered: Vec<bool> = received_of(dir.path(), "thread/start")
                .iter()
                .map(|m| m["params"].get("dynamicTools").is_some())
                .collect();
            assert_eq!(offered, [false, true, false, true]);
            assert_eq!(spawns(dir.path()), 2);
            // The unknown name and the sandbox, each once in all these turns.
            assert_eq!(p.told.lock().unwrap().len(), 2);
        }

        /// At the start the user is told what is certain by then.
        #[test]
        fn the_start_tells_about_agent_tools() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(dir.path(), "");
            let told = |tools: &str, more: &str| {
                let cfg: Config = toml::from_str(&format!(
                    "[provider]\nkind = \"codex-cli\"\n[provider.codex-cli]\nbin = {bin:?}\n{tools}\n{more}"
                ))
                .unwrap();
                let source = ConfigSource::default();
                let p = CodexCodeProvider::from_config(&cfg, &source).unwrap();
                let mut told: Vec<String> = p.told.lock().unwrap().iter().cloned().collect();
                told.sort();
                // The first request does not repeat it.
                p.offer(&crate::tools::ToolRegistry::build(&cfg, None, None).specs());
                let after = p.told.lock().unwrap().len();
                (told, after)
            };
            let (first, after) = told("agent_tools = [\"bash\", \"nonsense\"]", "");
            assert_eq!((first.len(), after), (2, 2), "{first:?}");
            assert!(first[0].contains("\"nonsense\"") && first[1] == "sandbox");
            for quiet in ["", "agent_tools = []", "agent_tools = [\"send_to\"]"] {
                assert_eq!(told(quiet, ""), (Vec::new(), 0));
            }
            let (first, _) = told("agent_tools = [\"mcp\"]", "");
            assert!(first[0].contains("[mcp] servers"), "{first:?}");
            // What the persona takes away neither runs nor gets a notice.
            let mut cfg: Config = toml::from_str(&format!(
                "[provider]\nkind = \"codex-cli\"\n[provider.codex-cli]\nbin = {bin:?}\n\
                 agent_tools = [\"all\"]"
            ))
            .unwrap();
            cfg.start.allowed_tools = Some(vec!["send_to".into(), "read".into()]);
            cfg.start.denied_tools = Some(vec!["read".into()]);
            let p = CodexCodeProvider::from_config(&cfg, &ConfigSource::default()).unwrap();
            assert!(p.told.lock().unwrap().is_empty());
            // With servers, only the first request can tell.
            let server = "[[mcp.servers]]\nname = \"x\"\ncommand = \"x\"";
            let (first, after) = told("agent_tools = [\"mcp\"]", server);
            assert_eq!((first.len(), after), (0, 1));
        }

        /// Neither the requests nor the banner speak of tools of agent-cli where
        /// nobody is asked and none are written.
        #[test]
        fn the_default_tools_need_a_person_at_the_prompt() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(dir.path(), "");
            for (at_prompt, tools, offered) in [
                (true, "", 3),
                (false, "", 0),
                (true, "agent_tools = []", 0),
                (false, "agent_tools = [\"bash\"]", 1),
            ] {
                let mut cfg: Config = toml::from_str(&format!(
                    "[provider]\nkind = \"codex-cli\"\n[provider.codex-cli]\nbin = {bin:?}\n{tools}"
                ))
                .unwrap();
                cfg.start.at_prompt = at_prompt;
                let p = CodexCodeProvider::from_config(&cfg, &ConfigSource::default()).unwrap();
                assert_eq!(p.offer(&agent_specs()).names().count(), offered);
                assert_eq!(p.capabilities().tool_use, offered > 0);
            }
        }

        #[tokio::test]
        async fn an_empty_agent_tools_sends_what_was_sent_without_the_feature() {
            let requests = |agent_tools: Option<Vec<String>>, tools: Vec<ToolSpec>| async move {
                let dir = tempfile::tempdir().unwrap();
                let p = provider(scenario(dir.path(), ""), |s| {
                    s.transport = Transport::AppServer;
                    s.agent_tools = agent_tools;
                });
                for history in [&[user("a")][..], &[user("a"), user("b")]] {
                    let mut stream = open(&p, history, &tools).await;
                    let evs = within(drain(&mut stream)).await;
                    assert!(errors_of(&evs).is_empty(), "{evs:?}");
                }
                received(dir.path())
            };
            let off = requests(Some(Vec::new()), agent_specs()).await;
            assert_eq!(off, requests(None, Vec::new()).await);
            assert!(off[0]["params"].get("capabilities").is_none());
            assert!(off[2]["params"].get("dynamicTools").is_none());
        }

        #[tokio::test]
        async fn a_refused_offer_names_the_way_back() {
            let dir = tempfile::tempdir().unwrap();
            let p = app_server(
                dir.path(),
                r#"
    *'"method":"thread/start"'*)
      say '{"id":'$id',"error":{"code":-32600,"message":"dynamic tool name is reserved: x"}}' ;;
"#,
            );
            let mut stream = open(&p, &[user("a")], &agent_specs()).await;
            let errors = errors_of(&within(drain(&mut stream)).await);
            assert!(errors[0].contains("name is reserved"), "{errors:?}");
            assert!(errors[0].contains("agent_tools = []"), "{errors:?}");
            drop(stream);
            // Without an offer it is not the reason.
            let errors = errors_of(&run_app_turn(&p, &[user("a")]).await);
            assert!(!errors[0].contains("agent_tools"), "{errors:?}");
        }
    }
}
