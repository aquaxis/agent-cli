//! Codex CLI provider.
//!
//! Drives the locally installed `codex` CLI as an agent-cli backend, so a
//! user who starts `agent-cli` gets OpenAI Codex underneath, wrapped in
//! agent-cli's own layers (REPL, personas, peer IPC, logging). This module is
//! the codex-CLI sibling of [`crate::ai::claude_code`]: the same delegation
//! rule, the same stream-driven child, a deliberately smaller flag surface —
//! codex exposes no external tool list and no system-prompt flags, and a
//! different session mechanism (codex's own threads, resumed by id).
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
//!   only when `add_dir` is set, because `runtimeWorkspaceRoots` needs it;
//! * first turn: `thread/start` `{cwd, sandbox, approvalPolicy, model?}` —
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
//! unanswered one would hold the turn until its time limit.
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
//! execute the same command a second time. `capabilities().tool_use` is
//! false accordingly. (Probed on this cycle's session: typed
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
//!
//! A setting without a counterpart selects `items` when no wire is written in
//! the config, with a notice; next to a written app-server it is an error.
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
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::Lines;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::Instant;

use crate::ai::cli_child;
use crate::ai::opencode::flatten_history;
use crate::ai::{
    join_system, join_user_since, Capabilities, EventStream, Message, Provider, ProviderContext,
    ProviderEvent, ToolSpec,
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
            notices,
        })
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
    let (system, body) = flatten_history(messages);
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
    /// The server's stdin: one JSON line per request.
    stdin: ChildStdin,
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
        _ => None,
    }
}

/// The classified method name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MethodName {
    /// `item/agentMessage/delta`: `params.delta` is token-grain reply text.
    AgentDelta,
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
        "item/tool/call" => (
            json!({ "contentItems": [], "success": false }),
            ("a tool of agent-cli", field("tool")),
        ),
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

impl AppServer {
    /// Write one JSON line. Bounded by `deadline`: a child that stopped reading
    /// would otherwise block the write for ever once the pipe is full.
    async fn write_line(
        &mut self,
        mut line: String,
        deadline: Instant,
    ) -> std::result::Result<(), RpcError> {
        line.push('\n');
        let write = async {
            self.stdin.write_all(line.as_bytes()).await?;
            self.stdin.flush().await
        };
        match tokio::time::timeout_at(deadline, write).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                let tail = self.stderr_at_exit().await;
                Err(RpcError::Write(format!("{e} {tail}")))
            }
            Err(_) => Err(RpcError::TimedOut(self.stderr_now())),
        }
    }

    /// The next message, with every request from the server already refused.
    async fn next_message(
        &mut self,
        deadline: Instant,
    ) -> std::result::Result<RpcMessage, RpcError> {
        let read = tokio::time::timeout_at(deadline, read_message(&mut self.stdout)).await;
        let msg = match read {
            Err(_) => return Err(RpcError::TimedOut(self.stderr_now())),
            Ok(None) => return Err(RpcError::Lost(self.stderr_at_exit().await)),
            Ok(Some(RpcMessage::Malformed)) => {
                return Err(RpcError::Malformed(self.stderr_now()));
            }
            Ok(Some(msg)) => msg,
        };
        if let RpcMessage::Request { id, method, params } = &msg {
            let answer = match refusal(method, params).0 {
                Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
            };
            self.write_line(answer.to_string(), deadline).await?;
        }
        Ok(msg)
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
        self.write_line(request(id, method, params), deadline)
            .await?;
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
    /// the next one. False when the end did not come.
    async fn interrupt(&mut self, seq: &AtomicU64, thread: &str, turn: &str) -> bool {
        let deadline = Instant::now() + INTERRUPT_GRACE;
        let id = seq.fetch_add(1, Ordering::Relaxed);
        let params = json!({ "threadId": thread, "turnId": turn });
        let line = request(id, "turn/interrupt", params);
        if self.write_line(line, deadline).await.is_err() {
            return false;
        }
        let (mut answered, mut ended) = (false, false);
        while !(answered && ended) {
            match self.next_message(deadline).await {
                // An error answer too: the turn ended by itself meanwhile, and
                // its end is on the way or already read.
                Ok(RpcMessage::Answer(got, _)) if got == json!(id) => answered = true,
                Ok(RpcMessage::Notice(Some(MethodName::TurnCompleted), params)) => {
                    ended |= turn_id_of(&params) == Some(turn);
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

/// The link as one turn holds it, exclusively and to its end. Dropping it in
/// the middle is how a turn is cancelled, so the clean-up is in `Drop`.
struct LinkGuard {
    /// `Some` until `drop` hands it on.
    slot: Option<OwnedMutexGuard<Option<AppServer>>>,
    seq: Arc<AtomicU64>,
    inbox: VecDeque<Incoming>,
    state: LinkState,
}

impl LinkGuard {
    /// Replace the server; `None` ends the child.
    fn set_server(&mut self, server: Option<AppServer>) {
        if let Some(slot) = self.slot.as_mut() {
            **slot = server;
        }
    }

    /// [`AppServer::call`], with the link dropped unless its state is known
    /// afterwards. A late answer would otherwise be read by the next request,
    /// and every later one be off by one.
    async fn call(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> std::result::Result<Value, RpcError> {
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
    /// was awaited. An error drops the link.
    async fn next(&mut self, deadline: Instant) -> std::result::Result<Incoming, RpcError> {
        loop {
            if let Some(item) = self.inbox.pop_front() {
                return Ok(item);
            }
            let Some(server) = self.slot.as_mut().and_then(|slot| slot.as_mut()) else {
                return Err(RpcError::Lost(String::new()));
            };
            match server.next_message(deadline).await {
                Ok(msg) => self.inbox.extend(incoming(msg)),
                Err(e) => {
                    self.state = LinkState::Idle;
                    self.set_server(None);
                    return Err(e);
                }
            }
        }
    }

    /// Empty the inbox, keeping the lines about refused requests: the
    /// notifications belong to no turn of ours.
    fn take_refusals(&mut self) -> Vec<String> {
        self.inbox
            .drain(..)
            .filter_map(|item| match item {
                Incoming::Refused(line) => Some(line),
                Incoming::Notice(..) => None,
            })
            .collect()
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
            return;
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
        runtime.spawn(async move {
            let stopped = match slot.as_mut() {
                Some(server) => server.interrupt(&seq, &thread, &turn).await,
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
    /// Reply text (token-grain delta or a deduplicated replay).
    Text(String),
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
                Some(TurnEvent::Text(delta.to_string()))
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
                Some(TurnEvent::Text(text.to_string()))
            }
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
async fn spawn_app_server(settings: &Settings) -> Result<AppServer> {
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
        let entry = cfg.provider.codex_code.clone().unwrap_or_default();
        let bin = resolve_bin(entry.bin.as_deref().unwrap_or(DEFAULT_BIN))?;
        let settings = Settings::from_entry(&entry, bin)?;
        for notice in &settings.notices {
            tracing::warn!("{notice}");
        }
        Ok(Self::new(
            settings,
            ProviderContext::new(source, None, None),
        ))
    }

    fn new(settings: Settings, context: ProviderContext) -> Self {
        Self {
            settings,
            context,
            resume_id: Mutex::new(None),
            sent: Mutex::new(0),
            current_system: Mutex::new(None),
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
    }

    /// The prompt text for this turn, and how the session advances.
    ///
    /// A fresh persistent leg carries the whole transcript flat (with the
    /// system text prepended — codex is seeing this conversation for the
    /// first time) and records the thread it opens; a resume leg sends only
    /// the user turns codex has not seen; an ephemeral leg re-flattens every
    /// turn (each conversation stands alone). A persona change re-enters
    /// fresh, as the claude-cli resident path respawns on one.
    ///
    /// A resume leg without anything new means that the recorded state does
    /// not belong to this history: it re-enters fresh, too. An empty prompt is
    /// never sent.
    async fn plan_for_turn(&self, messages: &[Message]) -> Result<TurnPlan> {
        let system = join_system(messages);
        if *self.current_system.lock().await != system {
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
        })
    }

    /// Advance the delivery watermarks after a committed turn: the history
    /// count and the system text this turn left codex holding. Called exactly
    /// where a turn's acceptance is established (below), never on a failed
    /// delivery.
    async fn commit_delivery(&self, delivered: usize, system: Option<String>) {
        *self.sent.lock().await = delivered;
        *self.current_system.lock().await = system;
    }

    /// One child per turn for the exec wires; the resident JSON-RPC child
    /// (`self.server`, spawned on first use) for the app-server.
    async fn turn(&self, messages: &[Message]) -> Result<EventStream<'_>> {
        match self.settings.transport {
            Transport::Items | Transport::OneShot => self.exec_turn(messages).await,
            Transport::AppServer => self.app_server_turn(messages).await,
        }
    }

    /// Spawn an app-server child and greet it with `initialize`. On failure
    /// the child is gone with the returned error.
    async fn open_server(&self) -> Result<AppServer> {
        let failed = |stage: &str, detail: String| {
            AppError::provider("codex-cli", self.error(stage, self.with_way_back(detail)))
        };
        let mut server = spawn_app_server(&self.settings)
            .await
            .map_err(|e| failed("the codex app-server could not be started", e.to_string()))?;
        let mut params = json!({ "clientInfo": {
            "name": "agent-cli",
            "version": env!("CARGO_PKG_VERSION"),
        }});
        if !self.settings.add_dir.is_empty() {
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
        let _ = server.write_line(initialized.to_string(), deadline).await;
        Ok(server)
    }

    /// Take the link for one turn. A child that exited since the last one is
    /// replaced: its threads live in rollout files on disk, so the new one
    /// resumes them.
    async fn open_link(&self) -> Result<(LinkGuard, bool)> {
        let mut slot = self.server.clone().lock_owned().await;
        if let Some(server) = slot.as_mut() {
            if matches!(server.child.try_wait(), Ok(Some(_))) {
                *slot = None;
            } else {
                // What it said before this turn explains nothing in it, and a
                // full channel would drop the lines that do.
                let _ = server.stderr_now();
            }
        }
        let resident = slot.is_some();
        if !resident {
            *slot = Some(self.open_server().await?);
        }
        let link = LinkGuard {
            slot: Some(slot),
            seq: self.rpc_seq.clone(),
            inbox: VecDeque::new(),
            state: LinkState::Idle,
        };
        Ok((link, resident))
    }

    async fn app_server_turn(&self, messages: &[Message]) -> Result<EventStream<'_>> {
        let (link, resident) = self.open_link().await?;
        let plan = self.plan_for_turn(messages).await?;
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
        let stream = async_stream::stream! {
            let mut link = link;
            let deadline = Instant::now() + self.settings.turn_timeout;

            // --- Thread resolution -------------------------------------------
            let mut answer = link.call(method, params.clone(), deadline).await;
            // A resident child can die after `open_link` last looked. This leg
            // starts no turn, so it is repeated once on a new child.
            if resident && matches!(&answer, Err(e) if e.link_was_dead()) {
                match self.open_server().await {
                    Ok(server) => link.set_server(Some(server)),
                    Err(e) => {
                        yield ProviderEvent::Error { message: e.to_string() };
                        yield ProviderEvent::Done;
                        return;
                    }
                }
                answer = link.call(method, params, deadline).await;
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
                    yield ProviderEvent::Error { message: self.rpc_error(method, &e) };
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
            let turn = match link.call("turn/start", turn_params, deadline).await {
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
            self.commit_delivery(plan.delivered, plan.system).await;

            // --- Notifications until the turn's end --------------------------
            let mut reader = TurnReader::new(thread, turn);
            // Whether the output stands in the middle of a line.
            let mut mid_line = false;
            loop {
                let failure = match link.next(deadline).await {
                    Ok(Incoming::Refused(line)) => {
                        let lead = if mid_line { "\n" } else { "" };
                        mid_line = false;
                        yield ProviderEvent::Text { delta: format!("{lead}{line}\n") };
                        continue;
                    }
                    Ok(Incoming::Notice(name, params)) => match reader.feed(name, &params) {
                        None => continue,
                        Some(TurnEvent::Text(delta)) => {
                            if !delta.is_empty() {
                                mid_line = !delta.ends_with('\n');
                            }
                            yield ProviderEvent::Text { delta };
                            continue;
                        }
                        Some(TurnEvent::Ended(result)) => {
                            link.state = LinkState::Idle;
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
        let plan = self.plan_for_turn(messages).await?;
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
                            self.commit_delivery(delivered, system).await;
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
            // Tools are codex's own, executed inside it (probed: typed
            // command_execution items on fresh and resume legs); nothing is
            // offered to the agent loop.
            tool_use: false,
            thinking: false,
        }
    }

    fn model(&self) -> &str {
        self.settings.model.as_deref().unwrap_or("default")
    }

    async fn complete_stream(
        &self,
        messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<EventStream<'_>> {
        // `_tools` is unused by design: `codex exec` accepts no external tool
        // definitions (see the module header), so agent-cli's registry cannot
        // be offered to it — the same delegation rule claude-cli's module
        // header records.
        self.turn(messages).await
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
                let mut stream = p.complete_stream(&history, &[]).await.unwrap();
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
                let mut stream = p.complete_stream(&history, &[]).await.unwrap();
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
                let mut stream = p.complete_stream(&history, &[]).await.unwrap();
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
    }
}
