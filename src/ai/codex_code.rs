//! Codex CLI provider.
//!
//! Drives the locally installed `codex` CLI as an agent-cli backend, so a
//! user who starts `agent-cli` gets OpenAI Codex underneath, wrapped in
//! agent-cli's own layers (REPL, personas, peer IPC, logging). This module is
//! the codex-CLI sibling of [`crate::ai::claude_code`]: the same delegation
//! rule, the same stream-driven child, a deliberately smaller flag surface —
//! codex exposes no external tool list and no system-prompt flags, and a
//! different session mechanism (`thread.started`'s thread id feeding
//! `codex exec resume`).
//!
//! Observed against Codex CLI `0.166.0` (ChatGPT auth). The JSONL event
//! shapes (`thread.started` / `turn.started` / `item.*` / `turn.failed`) are
//! an implementation detail of that CLI; parsing ignores unknown types and
//! unparsable lines rather than failing the turn.
//!
//! ## App-server mode (`app_server = true`) — JSON access to Codex
//!
//! The alternative access path (probed end-to-end against `0.172.0`, see
//! `.aiprj/AI_LOG/2026-12-04_00{0,2,3}.md`) speaks JSON (JSON-RPC 2.0,
//! newline-delimited over stdio) to one **resident**
//! `codex app-server --listen stdio://` child:
//!
//! * `initialize` (`clientInfo{name,version}`) — once per link;
//! * first turn: `thread/start` `{cwd, sandbox, approvalPolicy?, model?}` —
//!   later turns of a persistent session: `thread/resume` `{threadId, …}` —
//!   a `session = "ephemeral"` turn: `thread/start` with `ephemeral:true`
//!   (a fresh thread every turn, never recorded for resume);
//! * every turn: `turn/start` `{threadId, input:[{type:"text",…}]}`;
//! * the turn ends at the `turn/completed` notification (or fails on a
//!   terminal `error` notification / JSON-RPC error reply); the thread id is
//!   recorded **only after** a completed turn — a thread with no completed
//!   turn has no rollout and cannot be resumed (probe caveat).
//!
//! Replies are correlated by request `id`; server notifications are mapped by
//! method. `item/agentMessage/delta` gives token-grain reply text (richer
//! than the exec wire) and the completed-turn items replay any text that
//! never crossed as a delta — the two together are deduplicated per item.
//! The delegation rule is unchanged: `command_execution` items are observed
//! but never converted to tool use — the command already ran inside codex.
//! Resume failure (the probed `no rollout found for thread id …` /
//! `thread not found: …` JSON-RPC errors) is session lost: the recorded
//! thread id is dropped and the next turn re-enters with a fresh thread.
//! Killing or losing the child is also survivable: thread ids live in
//! rollout files on disk, so a respawned server can resume them (probed
//! cross-process).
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
//! ## Sandbox and trust flags
//!
//! Codex's default sandbox is **read-only**: a workspace write without
//! `-s workspace-write` was rejected on the probed CLI ("writing is blocked
//! by read-only sandbox"). The claude-cli backend has `--permission-mode`;
//! its counterpart knobs live on `[provider.codex-cli]`: `sandbox` → `-s`
//! (`read-only` | `workspace-write` | `danger-full-access`; the backend
//! default is `workspace-write`, since delegation is exactly the shape that
//! must run commands), `add_dir` → repeated `--add-dir` (exec-level flags
//! reach a resume leg — probed), `approval_policy` →
//! `-c approval_policy=...`, `bypass_sandbox_and_approvals` →
//! `--dangerously-bypass-approvals-and-sandbox`, and `skip_git_repo_check`
//! (default `true`, emitting the probe-backed `--skip-git-repo-check`; set
//! `false` to honor codex's own trust gate — without it codex refuses to run
//! outside a trusted git directory, probed). `session = "ephemeral"` adds
//! `--ephemeral` every turn: codex persists no session files, so each
//! conversation stands alone and a `codex exec resume <tid>` after an
//! ephemeral conversation fails (probed).
//!
//! ## Session
//!
//! Every turn is one `codex exec` spawn; there is no resident child — codex
//! has no resident stdin protocol on the probed surface. Persistence across
//! turns is codex-side: a fresh run emits `thread.started` (thread id), later
//! turns spawn `codex exec resume <thread_id> --json` (probe-verified
//! geometry: exec-level flags precede the `resume` subcommand, and the
//! sandbox and model knobs reach the resumed run). The transcript is never
//! re-sent; codex holds the history — on the probed CLI, five turns on one
//! thread rode stdin prompts (`-`, closed after each write) while
//! input_tokens climbed 13,094 → 52,496, mostly cached.
//!
//! ## Errors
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
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::Lines;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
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

/// Output granularity. Codex emits whole texts per completed item — no
/// token-level deltas on the probed exec surface — but `--json` streams
/// items as they happen; `oneshot` buffers the whole turn and yields the
/// final reply once (read back from `--output-last-message`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transport {
    /// `--json`: items as they arrive (turn-grain, not token-grain).
    Items,
    /// No `--json`: the whole reply at end of turn via `-o`.
    OneShot,
    /// One resident `codex app-server --listen stdio://` child, newline-
    /// delimited JSON-RPC 2.0 (probed against 0.172.0).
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
    /// JSON access through a resident `codex app-server` child. Opt-in
    /// (`[provider.codex-cli] app_server = true`): an existing deployment
    /// that never sets it keeps the per-turn `codex exec` wire unchanged.
    /// The exec-only knobs have no counterpart in the JSON protocol; a
    /// setting that would change the exec argv is rejected in this mode.
    /// (The flag's work is done at parse: `from_entry` translates
    /// `app_server = true` into `Transport::AppServer`, so the field itself
    /// is never read afterwards.)
    #[allow(dead_code)]
    pub app_server: bool,
}

impl Settings {
    fn from_entry(entry: &ProviderEntry, bin: PathBuf) -> Result<Self> {
        // The exec-only knobs are validated against the chosen wire here, at
        // construction: the app-server protocol has no counterpart for them
        // (no flags on the resident child's argv, no per-turn argv at all).
        let app_server = entry.app_server.unwrap_or(false);
        let transport = cli_child::parse_enum(
            "codex-cli",
            "transport",
            entry.transport.as_deref(),
            &[
                ("items", Transport::Items),
                ("oneshot", Transport::OneShot),
                ("app-server", Transport::AppServer),
            ],
            if app_server {
                // `app_server = true` alone is the knob's whole point: it
                // selects the JSON wire without the transport spelling.
                Transport::AppServer
            } else {
                Transport::Items
            },
        )?;
        // Both spellings of the JSON wire (`app_server = true` and
        // `transport = "app-server"`) hit the same gate: the protocol has
        // no counterpart for the exec-only knobs, however the wire was
        // selected, and letting them slide would make the knob's parse-time
        // contract depend on which spelling the config happened to use.
        let wire_is_app_server = matches!(transport, Transport::AppServer);
        if wire_is_app_server || (app_server && entry.transport.is_some()) {
            let in_use = |name: &str, used: bool| used.then(|| name.to_string());
            // `transport` is its own conflict only when both spellings are
            // written at once (the flag already implies the wire; an explicit
            // spelling picks the same wire or contradicts it outright).
            let mut conflicts = Vec::new();
            if app_server && entry.transport.is_some() {
                conflicts.push("transport".to_string());
            }
            conflicts.extend(
                [
                    in_use("skip_git_repo_check", entry.skip_git_repo_check.is_some()),
                    in_use(
                        "bypass_sandbox_and_approvals",
                        entry.bypass_sandbox_and_approvals.is_some(),
                    ),
                    in_use("add_dir", entry.add_dir.as_ref().is_some_and(|v| !v.is_empty())),
                    in_use("extra_args", entry.extra_args.as_ref().is_some_and(|v| !v.is_empty())),
                ]
                .into_iter()
                .flatten(),
            );
            if !conflicts.is_empty() {
                return Err(AppError::provider(
                    "codex-cli",
                    format!(
                        "the app-server wire (transport = \"app-server\" or app_server = true) \
                         conflicts with exec-only config: {}.\n  \
                         The resident `codex app-server --listen stdio://` child takes no \
                         command-line flags and its protocol has no counterparts for them.\n  \
                         Drop {} to run the JSON wire.",
                        conflicts.join(", "),
                        if conflicts.len() == 1 { "it" } else { "them" }
                    ),
                ));
            }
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
            bypass_sandbox_and_approvals: entry.bypass_sandbox_and_approvals.unwrap_or(false),
            // Default true, probe-backed: agent-cli runs codex from its own
            // possibly-untrusted working directory, and delegation is exactly
            // the shape that must not ask before each tool (the claude-cli
            // delegation path behaves the same way).
            skip_git_repo_check: entry.skip_git_repo_check.unwrap_or(true),
            turn_timeout: Duration::from_secs(
                entry.turn_timeout_secs.unwrap_or(DEFAULT_TURN_TIMEOUT_SECS),
            ),
            extra_args: entry.extra_args.clone().unwrap_or_default(),
            app_server,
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

/// Build the child's argument vector. Pure: no I/O, so the flag set of every
/// session/transport combination is unit-testable, mirroring claude-cli's
/// `build_args`.
///
/// Flag order is fixed (and asserted by tests) so that changes are visible in
/// diffs, and follows the probe-verified geometry: exec-level flags come
/// first — the `resume` subcommand must come **after** them, because
/// `codex exec resume [OPTIONS] [SESSION_ID] [PROMPT]` rejects exec-level
/// flags placed past it (observed live: `resume tid --json …` fails with
/// "unexpected argument '-s' found", while flags placed on `exec` before the
/// subcommand reach the resumed run). Session shape, `extra_args`, then the
/// prompt tail — stdin marker `-` for the items transport, argv text for
/// one-shot.
pub(crate) fn build_args(s: &Settings, plan: &TurnPlan) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();

    if s.transport == Transport::Items {
        a.push("--json".into());
    }
    if s.transport == Transport::OneShot {
        a.push("--output-last-message".into());
        a.push(oneshot_file().to_string());
    }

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

    if s.transport == Transport::Items {
        // The prompt rides stdin (`-`), keeping user text out of argv and out
        // of process listings.
        a.push("-".into());
    } else {
        // One-shot: the prompt is the argv tail (`codex exec [OPTIONS]
        // [PROMPT]`, P5b's geometry).
        a.push(plan.prompt.clone());
    }
    a
}

/// The file one-shot turns write the reply to. Fixed relative name, dropped
/// after the turn: one child per turn, no concurrency within a provider.
pub(crate) fn oneshot_file() -> &'static str {
    ".agent-cli-codex-cli-last.txt"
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

/// The error signature of a request written to a dead link (a child that
/// exited earlier leaves the pipe closed; the first write on it fails with
/// EPIPE — the probed `Broken pipe (os error 32)`). Only a write failure
/// qualifies: a read-side EOF or timeout after a *delivered* request says
/// nothing about the link's writability and must not trigger a re-send.
fn is_dead_link_write(err: &AppError) -> bool {
    err.to_string().contains("app-server write failed")
}

/// Classifiers for the errors `rpc_call` raises while a request is waiting
/// for its answer. The messages are agent-cli's own formats (never server
/// text), so keying on them is internal string matching — the same rule
/// `is_dead_link_write` follows.
///
/// The timeout one is load-bearing for the link's lifetime: an unanswered
/// request leaves the server-side state unknown (the turn it opened may
/// still be running — an orphan), so the caller kills the link instead of
/// letting the orphan's later notifications reach the *next* turn's reads.
fn rpc_wait_timed_out(err: &AppError) -> bool {
    err.to_string().contains("link timed out waiting")
}

/// The link's read side is unusable from here on: stdout EOF or an
/// unparsable (corrupt-stream) line while waiting for an answer. The caller
/// drops the link; unlike the timeout above, no orphan turn is implied.
fn rpc_stream_lost(err: &AppError) -> bool {
    let text = err.to_string();
    text.contains("link lost (stdout EOF)") || text.contains("unparsable line")
}

/// A wait that resolved into *nothing usable*: no answer, a lost or corrupt
/// stream, or an answer that is not this request's. The caller drops the
/// link — the request may or may not have been accepted, so the server-side
/// turn state is unknowable. A **matched** error answer (the `{method}
/// failed: …` shape) is deliberately *not* here: the server definitively
/// refused the request and the stream is queue-clean, so the link may live on.
fn rpc_wait_unresolved(err: &AppError) -> bool {
    rpc_wait_timed_out(err)
        || rpc_stream_lost(err)
        || {
            let text = err.to_string();
            text.contains("out-of-order answer")
                || text.contains("answer is not a JSON-RPC response")
        }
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
/// is strictly single-flight and `rpc_seq` needs no interleaving handling.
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

/// The JSON-RPC message a link reader yields. A notification carries no id
/// ("result"/"error" messages must); an id-bearing answer may carry a result
/// or an error.
enum RpcMessage {
    Notice(Option<MethodName>, Value),
    /// An answer to a request: the id (passed through for diagnostics) and
    /// its `result`/`error` pair.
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

/// The server→client method names the driver maps; every other name keeps the
/// turn alive (the server may add methods; a notification is not an order).
fn class_of(method: &str) -> Option<MethodName> {
    match method {
        "item/agentMessage/delta" => Some(MethodName::AgentDelta),
        "item/started" => Some(MethodName::ItemStarted),
        "item/completed" => Some(MethodName::ItemCompleted),
        "turn/completed" => Some(MethodName::TurnCompleted),
        "error" => Some(MethodName::Error),
        _ => None,
    }
}

/// The classified method name.
enum MethodName {
    /// `item/agentMessage/delta`: `params.delta` is token-grain reply text.
    AgentDelta,
    /// An item came to life (typed item object; the parser records the id's
    /// item type so a later `item/completed` is classified).
    ItemStarted,
    /// An item is complete (typed item object).
    ItemCompleted,
    /// A turn reached a terminal state: `turn.completed` or `turn.failed`
    /// (probed status strings; the notification carries the whole Turn).
    TurnCompleted,
    /// A terminal `error`: `params.error.message` (TurnError.message), with
    /// `willRetry` telling whether the turn continues after it.
    Error,
}

/// Read one link line from the child's stdout into a message class. A line
/// that is not JSON or not a JSON-RPC object is malformed (a diagnostics line
/// riding stdout would corrupt the JSON stream — the driver treats the link
/// as broken on stderr noise, which is where the probes saw warnings).
async fn read_message(out: &mut Lines<BufReader<ChildStdout>>) -> Option<RpcMessage> {
    let line = match out.next_line().await {
        Ok(Some(line)) => line,
        _ => return None, // EOF: the link is gone.
    };
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Some(RpcMessage::Malformed);
    }
    let v = match serde_json::from_str::<Value>(trimmed) {
        Ok(v) => v,
        Err(_) => return Some(RpcMessage::Malformed),
    };
    // A notification carries no id; an answer carries one (the correlation key
    // the request builder allocates). A malformed line is not JSON or carries
    // neither member.
    if let Some((name, params)) = v
        .get("method")
        .and_then(|m| m.as_str())
        .map(|m| (m, v.get("params").cloned().unwrap_or(Value::Null)))
    {
        return Some(RpcMessage::Notice(class_of(name), params));
    }
    if let Some(id) = v.get("id") {
        let err = v.get("error").and_then(JsonRpcError::parse);
        let result = v.get("result").cloned();
        // The server's JSON-RPC is strict: a request carrying both members is
        // invalid, so `result` and `error` are mutually exclusive here.
        return Some(RpcMessage::Answer(id.clone(), (result, err)));
    }
    Some(RpcMessage::Malformed)
}

/// Build one JSON-RPC 2.0 request line.
fn request(id: u64, method: &str, params: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
}

/// The knobs of one app-server turn, resolved from the settings and the
/// provider's session state.
struct AppServerTurnSpec {
    /// The thread id a persistent resumption re-enters, if any.
    resume: Option<String>,
    /// `thread/start` with `ephemeral:true` — each conversation stands alone
    /// (the counterpart of exec mode's `--ephemeral`, probed schema field
    /// `ephemeral` on both `ThreadStartParams` and the wire's thread echo).
    ephemeral: bool,
}

/// A turn's classification of one server notification: what the driver emits
/// and how the state machine moves.
enum AppServerEvent {
    /// Reply text (token-grain delta or a deduplicated replay).
    Text(String),
    /// A non-observational failure to surface (never ends the turn by itself;
    /// a terminal `error` notification ends it below).
    Note(String),
    /// The turn reached its terminal state; the driver is done after yielding
    /// everything buffered before it.
    Terminal(Vec<ProviderEvent>),
    /// A request id answered outside the current turn (a late answer from an
    /// interrupted turn) — ignore it.
    Stale,
}

/// Send one request and await its answer on the link, passing through
/// notifications that arrive while the answer is in flight (the probes show a
/// `turn/started` for the turn request can be in flight before its answer).
/// Returns the notifications read along the way — classified, in arrival
/// order — followed by the answer's result, or the error to surface. A
/// notification is never dropped: what arrives during `turn/start`'s answer
/// wait belongs to the turn that request opened.
#[allow(clippy::type_complexity)]
async fn rpc_call(
    link: &mut AppServer,
    seq: &AtomicU64,
    method: &str,
    params: Value,
    deadline: Instant,
) -> Result<(Vec<(Option<MethodName>, Value)>, Value)> {
    let id = seq.fetch_add(1, Ordering::Relaxed);
    let line = request(id, method, params);
    link.stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| AppError::provider("codex-cli", format!("app-server write failed: {e}")))?;
    link.stdin
        .write_all(b"\n")
        .await
        .map_err(|e| AppError::provider("codex-cli", format!("app-server write failed: {e}")))?;
    link.stdin.flush().await.map_err(|e| {
        AppError::provider("codex-cli", format!("app-server write failed: {e}"))
    })?;
    let mut pending = Vec::new();
    loop {
        let msg = tokio::time::timeout_at(deadline, read_message(&mut link.stdout))
            .await
            .map_err(|_| {
                AppError::provider(
                    "codex-cli",
                    format!(
                        "app-server link timed out waiting for {method}. {}",
                        link.stderr_now()
                    ),
                )
            })?;
        match msg {
            None => {
                return Err(AppError::provider(
                    "codex-cli",
                    format!(
                        "app-server link lost (stdout EOF) while waiting for {method}. {}",
                        link.stderr_now()
                    ),
                ));
            }
            Some(RpcMessage::Notice(class, params)) => {
                // An answer is being awaited; a notification arriving now
                // belongs to the turn this call opened (the probed ordering:
                // the `turn/start` answer may come after `turn/started`) —
                // queued for the driver, which consumes them first.
                pending.push((class, params));
            }
            Some(RpcMessage::Malformed) => {
                return Err(AppError::provider(
                    "codex-cli",
                    format!(
                        "app-server link sent an unparsable line while waiting for {method}. {}",
                        link.stderr_now()
                    ),
                ));
            }
            Some(RpcMessage::Answer(answer_id, (result, err))) => {
                // Correlate the answer to its request. The provider is
                // strictly single-flight (the turn driver holds the slot
                // mutex across its run), so the next answer belongs to this
                // request; anything else is a protocol violation and is
                // surfaced instead of being misattributed to this call.
                if answer_id != json!(id) {
                    return Err(AppError::provider(
                        "codex-cli",
                        format!(
                            "app-server replied to id {answer_id} while waiting for id {id} ({method}) — \
                             out-of-order answer"
                        ),
                    ));
                }
                return match (result, err) {
                    (Some(result), None) => Ok((pending, result)),
                    (None, Some(err)) => Err(AppError::provider(
                        "codex-cli",
                        format!("{method} failed: {}", err.display()),
                    )),
                    _ => Err(AppError::provider(
                        "codex-cli",
                        format!("{method} answer is not a JSON-RPC response"),
                    )),
                };
            }
        }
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

/// One reply item's emission state (per turn): whether its text flowed as
/// token-grain deltas (the whole replayed text would duplicate it) or nothing
/// crossed yet (a completed/replayed item is yielded whole).
#[derive(Default)]
struct Seen {
    /// Reply item ids whose text was already emitted in full.
    items: HashSet<String>,
    /// Item ids whose text crossed (at least partly) as deltas; a later
    /// completed-item replay of the same id is swallowed whole.
    delta_ids: HashSet<String>,
}

impl Seen {
    /// Consume one notification's classification input.
    fn feed(
        &mut self,
        name: &MethodName,
        params: &Value,
    ) -> Option<AppServerEvent> {
        match name {
            MethodName::AgentDelta => {
                // Token-grain reply text; params keys probed as
                // {threadId, turnId, itemId, delta}.
                let delta = params.get("delta").and_then(|d| d.as_str())?;
                // Item id may be absent on a degenerate server; the pair key
                // degrades to a bare text key then.
                let item = params
                    .get("itemId")
                    .and_then(|i| i.as_str())
                    .unwrap_or("");
                // The deltas only mark the item's presence — a later
                // completed-item replay is swallowed for it. Consecutive
                // chunk contents are NOT deduped: the server is free to
                // re-send a delta chunk with identical text (e.g. after a
                // reconnect or an internal replay), and dropping it here
                // would truncate the reply.
                self.delta_ids.insert(item.to_string());
                Some(AppServerEvent::Text(delta.to_string()))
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
                let id = item
                    .get("id")
                    .and_then(|i| i.as_str())
                    .unwrap_or(text)
                    .to_string();
                if !id.is_empty() && self.items.contains(&id) {
                    return Some(AppServerEvent::Stale);
                }
                if !id.is_empty() {
                    self.items.insert(id.clone());
                }
                if self.delta_ids.contains(id.as_str()) || text.is_empty() {
                    return None;
                }
                Some(AppServerEvent::Text(text.to_string()))
            }
            MethodName::ItemStarted => {
                // Observational; nothing to surface. (command_execution items are
                // observed but never translated to tool use — the delegation
                // rule.)
                None
            }
            MethodName::TurnCompleted => {
                // Terminal state. `completed` is success; any other terminal
                // status (the probed failed-state name) is an error.
                let status = turn_status(params);
                Some(AppServerEvent::Terminal(match status {
                    "completed" => Vec::new(),
                    "" => vec![ProviderEvent::Error {
                        message: "codex-cli: turn ended without a status".to_string(),
                    }],
                    other => {
                        let mut events = Vec::new();
                        if let Some(msg) = turn_error_text(params) {
                            events.push(ProviderEvent::Error { message: msg });
                        }
                        events.push(ProviderEvent::Error {
                            message: format!("codex-cli: turn ended with status {other}"),
                        });
                        events
                    }
                }))
            }
            MethodName::Error => {
                // A terminal `error` notification: {threadId, turnId, error:
                // {message, willRetry}}. Only a terminal error ends the turn;
                // `willRetry: true` means codex is still working.
                let retrying = params.get("willRetry").and_then(|w| w.as_bool());
                let msg = params
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("codex reported an error");
                if retrying == Some(true) {
                    return Some(AppServerEvent::Note(format!("codex: {msg}")));
                }
                Some(AppServerEvent::Terminal(vec![ProviderEvent::Error {
                    message: format!("codex: {msg}"),
                }]))
            }
        }
    }
}

/// Spawns the resident `codex app-server --listen stdio://` child. The argv
/// carries nothing else: every knob maps into JSON-RPC request params (the
/// `exec`-only flags have no counterpart on this wire — enforced at config).
async fn spawn_app_server(bin: &std::path::Path) -> Result<AppServer> {
    let mut cmd = Command::new(bin);
    cmd.arg("app-server")
        .arg("--listen")
        .arg("stdio://")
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

/// The JSON params every thread request carries: the knobs map 1:1 from the
/// exec flags (schema `SandboxMode` accepts codex's sandbox spellings; the
/// approval policy passes through unvalidated, as exec does). `extra_args`
/// and the exec-only knobs are rejected at config in this mode.
fn thread_params(settings: &Settings, cwd: &str) -> Value {
    let mut p = json!({
        "cwd": cwd,
        "sandbox": settings.sandbox,
    });
    if let Some(policy) = &settings.approval_policy {
        p["approvalPolicy"] = json!(policy);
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
    /// on the first turn). `None` also marks a dead link; the turn driver
    /// holds this mutex while its turn runs, so the link is single-flight.
    server: Mutex<Option<AppServer>>,
    /// Monotonic JSON-RPC request-id counter (allocate before sending a
    /// request; correlated replies carry the same `id`).
    rpc_seq: AtomicU64,
}

impl CodexCodeProvider {
    pub fn from_config(cfg: &Config, source: &ConfigSource) -> Result<Self> {
        // An absent [provider.codex-cli] section is fine: every key has a
        // default, and the backend needs no credentials of its own (codex
        // carries its own authentication, as the claude-cli backend does).
        let entry = cfg.provider.codex_code.clone().unwrap_or_default();
        let bin = resolve_bin(entry.bin.as_deref().unwrap_or(DEFAULT_BIN))?;
        let settings = Settings::from_entry(&entry, bin)?;
        Ok(Self {
            settings,
            context: ProviderContext::new(source, None, None),
            resume_id: Mutex::new(None),
            sent: Mutex::new(0),
            current_system: Mutex::new(None),
            server: Mutex::new(None),
            rpc_seq: AtomicU64::new(1),
        })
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
    async fn plan_for_turn(&self, messages: &[Message]) -> Result<TurnPlan> {
        let system = join_system(messages);
        {
            let recorded = self.current_system.lock().await;
            if *recorded != system {
                drop(recorded);
                self.clear_thread().await;
            }
        }
        let action = {
            let guard = self.resume_id.lock().await;
            self.settings.session_action(guard.as_deref())
        };
        let sent = self.sent.lock().await;
        let prompt = match &action {
            SessionAction::Resume(_) => join_user_since(messages, *sent),
            // Fresh and sessionless legs both carry the conversation flat:
            // codex holds nothing of it yet.
            _ => fresh_prompt(messages),
        };
        drop(sent);
        // Not committed yet: the watermark and the system text advance only at
        // the turn's commit points (see `commit`), so a turn that fails before
        // its delivery is confirmed leaves the watermarks untouched and the
        // next resume leg re-sends everything still undelivered.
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

    /// One child per turn: `--json` streams the items, one-shot buffers the
    /// turn and reads `-o`'s file afterwards. App-server mode drives the
    /// resident JSON-RPC child instead (`self.server`, spawned on first use).
    async fn turn(&self, messages: &[Message]) -> Result<EventStream<'_>> {
        match self.settings.transport {
            Transport::Items => self.items_turn(messages).await,
            Transport::OneShot => self.oneshot_turn(messages).await,
            Transport::AppServer => self.app_server_turn(messages).await,
        }
    }

    /// Spawn a fresh app-server child and greet it with `initialize` — the
    /// whole open sequence, **without touching the `server` mutex**. Greeting
    /// first and storing after means a failed open leaves the caller's slot
    /// untouched. Called from `ensure_server` (between its two lock windows)
    /// and from the mid-turn EPIPE recovery in `app_server_turn`, whose link
    /// guard is still held there — re-locking in that context would
    /// self-deadlock (a tokio Mutex is not reentrant), so this helper must
    /// stay lock-free.
    async fn open_server(&self) -> Result<AppServer> {
        let mut server = spawn_app_server(&self.settings.bin).await?;
        let deadline = Instant::now() + self.settings.turn_timeout;
        rpc_call(
            &mut server,
            &self.rpc_seq,
            "initialize",
            json!({ "clientInfo": {
                "name": "agent-cli",
                "version": env!("CARGO_PKG_VERSION"),
            }}),
            deadline,
        )
        .await
        .inspect_err(|_| {
            let _ = server.stderr_now();
        })?;
        Ok(server)
    }

    /// Ensure a live app-server link: an absent slot — or one holding a child
    /// that died between turns — is replaced by a fresh `codex app-server
    /// --listen stdio://` child, which is then greeted with `initialize` (the
    /// handshake the probes ran first — its answer carries the server
    /// identity; only its arrival is load-bearing). A dead link is detected by
    /// reaping the child (`try_wait`), so the next turn respawns it
    /// transparently: thread ids live in rollout files on disk, so the new
    /// link resumes them (probed cross-process). Any failure clears the slot
    /// again.
    async fn ensure_server(&self) -> Result<()> {
        {
            let mut slot = self.server.lock().await;
            let reaped = match slot.as_mut() {
                None => true,
                Some(server) => match server.child.try_wait() {
                    // Alive — the common case: keep the link.
                    Ok(None) => false,
                    // Exited between turns (or mid-turn, by the driver): the
                    // slot is replaced below; reap the status so no zombie
                    // lingers.
                    Ok(_) => true,
                    Err(_) => false,
                },
            };
            if !reaped {
                return Ok(());
            }
            *slot = None;
        }
        // The open itself runs outside the lock (`open_server` never locks):
        // spawning + `initialize` can take seconds, and a turn driver waiting
        // on the mutex must not extend that wait by the open's duration. The
        // store below races nothing: the only other slot writes are this
        // method again (single-flight turn driver) and the mid-turn recovery,
        // which holds its own guard across its whole run.
        let server = self.open_server().await?;
        *self.server.lock().await = Some(server);
        Ok(())
    }

    async fn app_server_turn(&self, messages: &[Message]) -> Result<EventStream<'_>> {
        let plan = self.plan_for_turn(messages).await?;
        let cwd = std::env::current_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|_| ".".to_string());
        let spec = AppServerTurnSpec {
            resume: match &plan.session {
                SessionAction::Resume(id) => Some(id.clone()),
                _ => None,
            },
            ephemeral: plan.session == SessionAction::None,
        };
        // The single-flight invariant lives here: `ensure_server` re-opens a
        // dead link before this turn claims the mutex for its whole run.
        self.ensure_server().await?;
        let prompt = plan.prompt;
        // Rides to the commit point(s): a failed turn must not advance the
        // delivery watermarks (`sent`/`current_system`), so the values are
        // cloned out of the plan before the stream owns them.
        let delivered = plan.delivered;
        let system = plan.system.clone();
        let stream = async_stream::stream! {
            let mut link = self.server.lock().await;
            // `ensure_server` returned only moments ago; a missing link now is
            // the child dying in between — fail the turn cleanly.
            if link.is_none() {
                yield ProviderEvent::Error {
                    message: self.error(
                        "codex-cli: app-server link lost",
                        "the resident server exited before the turn",
                    ),
                };
                yield ProviderEvent::Done;
                return;
            }
            let deadline = Instant::now() + self.settings.turn_timeout;

            // --- Thread resolution -------------------------------------------
            let (method, params) = match (&spec.resume, spec.ephemeral) {
                (Some(id), _) => {
                    let mut p = thread_params(&self.settings, &cwd);
                    p["threadId"] = json!(id);
                    ("thread/resume", p)
                }
                (_, true) => {
                    let mut p = thread_params(&self.settings, &cwd);
                    p["ephemeral"] = json!(true);
                    ("thread/start", p)
                }
                _ => ("thread/start", thread_params(&self.settings, &cwd)),
            };
            // The link is re-opened exactly once here: a write that dies with
            // EPIPE says the child exited after `ensure_server` last looked
            // (or raced the reap) — the retry below is what makes the whole
            // class of between-death-and-detection races a non-event instead
            // of a failed turn.
            let (mut pending, reply) = loop {
                let attempt = rpc_call(
                    link.as_mut().expect("link vanished"),
                    &self.rpc_seq,
                    method,
                    params.clone(),
                    deadline,
                )
                .await;
                match attempt {
                    Ok(pair) => break pair,
                    Err(e) if is_dead_link_write(&e) => {
                        // The link is unwritable; replace it (dropping the slot
                        // kills the corpse) and greet a fresh child with
                        // `initialize` before re-sending the request.
                        //
                        // Deadlock note: the slot mutex is held for the whole
                        // turn, so `ensure_server` (which re-locks it) must
                        // NOT run here — `open_server` does its work without
                        // touching the lock, and the fresh link is installed
                        // through the already-held guard.
                        *link = None;
                        let reopened = match self.open_server().await {
                            Ok(server) => server,
                            Err(rl) => {
                                yield ProviderEvent::Error {
                                    message: self.error(
                                        "codex-cli: app-server link lost",
                                        format!("the resident server could not be re-opened: {rl}"),
                                    ),
                                };
                                yield ProviderEvent::Done;
                                return;
                            }
                        };
                        *link = Some(reopened);
                        // One retry: a second write failure is a real failure
                        // (the fresh link died too) and surfaces as such.
                        let retried = rpc_call(
                            link.as_mut().expect("link vanished"),
                            &self.rpc_seq,
                            method,
                            params.clone(),
                            deadline,
                        )
                        .await;
                        match retried {
                            Ok(pair) => break pair,
                            Err(e) => {
                                if is_resume_not_found(&e.to_string()) {
                                    self.clear_thread().await;
                                    yield ProviderEvent::Error {
                                        message: self.error(
                                            "codex-cli: thread/resume failed (session lost)",
                                            e,
                                        ),
                                    };
                                } else {
                                    yield ProviderEvent::Error {
                                        message: self
                                            .error(&format!("codex-cli: {method} failed"), e),
                                    };
                                }
                                yield ProviderEvent::Done;
                                return;
                            }
                        }
                    }
                    // Any other failure keeps the link (which may be healthy —
                    // e.g. a resume whose rollout is unknown to this server) and
                    // is handled exactly as before.
                    Err(e) => {
                        if is_resume_not_found(&e.to_string()) {
                            self.clear_thread().await;
                            yield ProviderEvent::Error {
                                message: self.error(
                                    "codex-cli: thread/resume failed (session lost)",
                                    e,
                                ),
                            };
                        } else {
                            yield ProviderEvent::Error {
                                message: self.error(&format!("codex-cli: {method} failed"), e),
                            };
                        }
                        yield ProviderEvent::Done;
                        return;
                    }
                }
            };
            let thread = match thread_id_of(&reply) {
                Some(tid) => tid,
                None => {
                    yield ProviderEvent::Error {
                        message: self.error(
                            &format!("codex-cli: {method} carried no thread id"),
                            "the reply had no thread.id",
                        ),
                    };
                    yield ProviderEvent::Done;
                    return;
                }
            };

            // --- The turn ------------------------------------------------------
            let turn_params = json!({
                "threadId": thread.clone(),
                "input": [{ "type": "text", "text": prompt }],
            });
            let extra = match rpc_call(
                link.as_mut().expect("link vanished"),
                &self.rpc_seq,
                "turn/start",
                turn_params,
                deadline,
            )
            .await
            {
                // Notifications that raced ahead of the answer (`turn/started`
                // et al.) belong to this turn — consumed with the live stream.
                // The answer IS the commit point: codex has accepted the turn
                // (the whole flattened leg or the undelivered user turns rode
                // the request), so the delivery watermark advances here — a
                // turn that fails *before* this point (`thread/*` failure, a
                // dead-or-timed-out link at `turn/start`) leaves the
                // watermark untouched and the next resume leg re-sends.
                Ok((more, _turn)) => {
                    self.commit_delivery(delivered, system).await;
                    more
                }
                Err(e) if rpc_wait_unresolved(&e) => {
                    // A wait that ended with no definitive, matched answer: a
                    // deadline (the turn codex may have *accepted* could still
                    // be running — an orphan whose later notifications would
                    // feed the NEXT turn's reads, its deltas surfacing as the
                    // next turn's text and its terminal falsely ending it), a
                    // dead stream, or an answer that is not this request's.
                    // The link is untrustworthy: drop it (dropping the slot
                    // kills the child — and any orphan with it) and clear the
                    // thread so the next turn re-enters fresh rather than
                    // resuming a thread whose history is unknown. The delivery
                    // watermarks did not advance (the commit is the answer,
                    // which never came); the clear resets what the previous
                    // legs did advance, so the next leg re-sends everything.
                    *link = None;
                    self.clear_thread().await;
                    yield ProviderEvent::Error {
                        message: self.error("codex-cli: turn/start failed", e),
                    };
                    yield ProviderEvent::Done;
                    return;
                }
                Err(e) => {
                    // A matched error *answer*: codex refused the turn — no
                    // turn runs, and `rpc_call` left the stream queue-clean —
                    // so the resident link stays (app-server mode's whole
                    // point) and keeps serving the next turn. The thread is
                    // still cleared: the turn is not committed, so the next
                    // leg must re-send what codex never accepted.
                    self.clear_thread().await;
                    yield ProviderEvent::Error {
                        message: self.error("codex-cli: turn/start failed", e),
                    };
                    yield ProviderEvent::Done;
                    return;
                }
            };
            pending.extend(extra);

            // --- Notifications until the terminal state --------------------------
            // One notification, classified and yielded. A terminal state ends
            // the turn: its events flow first, a **completed** turn records
            // the thread id, then `Done` closes the stream.
            let mut seen = Seen::default();
            // Defined after `seen` so the macro's `seen.feed` resolves to it
            // (a macro body sees the identifiers in scope where it is *used*).
            macro_rules! feed {
                ($class:expr, $params:expr) => {
                    match ($class).and_then(|name| seen.feed(&name, &$params)) {
                        Some(AppServerEvent::Text(t)) => {
                            yield ProviderEvent::Text { delta: t };
                        }
                        Some(AppServerEvent::Note(m)) => {
                            yield ProviderEvent::Error { message: m };
                        }
                        Some(AppServerEvent::Terminal(evs)) => {
                            let ok = evs.is_empty();
                            for ev in evs {
                                yield ev;
                            }
                            if ok && !spec.ephemeral {
                                self.record_thread(&thread).await;
                            }
                            yield ProviderEvent::Done;
                            return;
                        }
                        _ => {}
                    }
                };
            }
            for (class, params) in pending {
                feed!(class, params);
            }
            loop {
                // Scoped so the read future's borrow of the link is dropped
                // before the arms below touch the link again.
                let msg = {
                    let fut = read_message(&mut link.as_mut().expect("link vanished").stdout);
                    tokio::time::timeout_at(deadline, fut).await
                };
                // Unwrap the timeout result; the terminal arms exit the turn
                // (their `yield`s ride the let-bound match, the value of which
                // is the unwrapped message in the non-terminal case).
                let msg = match msg {
                    // Timed out mid-turn: the server-side state is unknown, so
                    // the link is replaced (dropping the slot kills the child)
                    // and the thread cleared — the next turn re-enters fresh.
                    Err(_) => {
                        *link = None;
                        self.clear_thread().await;
                        yield ProviderEvent::Error {
                            message: self.error(
                                "codex-cli: turn timed out",
                                format!(
                                    "no terminal state within {:?}",
                                    self.settings.turn_timeout
                                ),
                            ),
                        };
                        yield ProviderEvent::Done;
                        return;
                    }
                    // stdout EOF: the link died mid-turn. Drop the slot (kills
                    // the child) and quote the stderr tail. A recorded thread
                    // id survives: rollout files live on disk, and a respawned
                    // link resumes them.
                    Ok(None) => {
                        let tail = link.as_mut().expect("link vanished").stderr_now();
                        *link = None;
                        yield ProviderEvent::Error {
                            message: self.error(
                                "codex-cli: app-server link lost mid-turn",
                                if tail.is_empty() {
                                    "the child exited".to_string()
                                } else {
                                    tail
                                },
                            ),
                        };
                        yield ProviderEvent::Done;
                        return;
                    }
                    Ok(Some(msg)) => msg,
                };
                match msg {
                    RpcMessage::Notice(class, params) => feed!(class, params),
                    // A request answered outside an awaited `rpc_call`: a late
                    // answer of an earlier (interrupted) turn — ignored.
                    RpcMessage::Answer(_, _) => {}
                    // An unparsable line corrupts the JSON-RPC stream; the link
                    // is dead for all practical purposes.
                    RpcMessage::Malformed => {
                        let tail = link.as_mut().expect("link vanished").stderr_now();
                        *link = None;
                        yield ProviderEvent::Error {
                            message: self.error(
                                "codex-cli: app-server link sent an unparsable line",
                                if tail.is_empty() {
                                    "the JSON stream is corrupt".to_string()
                                } else {
                                    tail
                                },
                            ),
                        };
                        yield ProviderEvent::Done;
                        return;
                    }
                }
            }
        };
        Ok(Box::pin(stream))
    }
    async fn items_turn(&self, messages: &[Message]) -> Result<EventStream<'_>> {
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
            loop {
                match tokio::time::timeout_at(deadline, parts.stdout.next_line()).await {
                    Err(_) => {
                        // A timed-out child is killed and the thread cleared:
                        // the next turn starts clean rather than resuming a
                        // turn whose state nobody knows.
                        let _ = parts.child.start_kill();
                        let _ = parts.child.wait().await;
                        self.clear_thread().await;
                        yield ProviderEvent::Error {
                            message: self.error("codex-cli: turn timed out", format!("no result within {:?}", self.settings.turn_timeout)),
                        };
                        yield ProviderEvent::Done;
                        return;
                    }
                    Ok(Err(e)) => {
                        self.clear_thread().await;
                        yield ProviderEvent::Error { message: self.error("codex-cli: read failed", e) };
                        yield ProviderEvent::Done;
                        return;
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
                        if ok {
                            // The clean exit is the commit point: the leg was
                            // delivered in full, so the watermark may advance
                            // and the next resume leg sends only what came
                            // after it. A failed turn (timeout, read error,
                            // nonzero exit, turn.failed) leaves the watermark
                            // untouched.
                            self.commit_delivery(delivered, system).await;
                            yield ProviderEvent::Done;
                        } else {
                            yield ProviderEvent::Error {
                                message: self.error(
                                    "codex-cli: ended without a result",
                                    format!("{exit_text} {stderr}"),
                                ),
                            };
                            yield ProviderEvent::Done;
                        }
                        return;
                    }
                    Ok(Ok(Some(line))) => {
                        let outcome = map_line(&line, &mut st);
                        if let Some(tid) = st.thread.take() {
                            self.record_thread(&tid).await;
                        }
                        for ev in outcome.events {
                            yield ev;
                        }
                        if outcome.turn_done {
                            return;
                        }
                    }
                }
            }
        };
        Ok(Box::pin(stream))
    }

    async fn record_thread(&self, tid: &str) {
        self.resume_id.lock().await.replace(tid.to_string());
    }

    /// One child per turn, no `--json`: the prompt rides argv, the reply is
    /// read back from `-o`'s file after the child exits. A one-shot
    /// conversation is sessionless by design — without `--json` no thread id
    /// is ever seen, so the turn always ends with the thread cleared.
    async fn oneshot_turn(&self, messages: &[Message]) -> Result<EventStream<'_>> {
        let plan = self.plan_for_turn(messages).await?;
        let args = build_args(&self.settings, &plan);
        // build_args leaves the `-` marker off for this transport: the prompt
        // is the argv tail (claude-cli's `plan.prompt` geometry, P5b).

        let output = tokio::time::timeout(self.settings.turn_timeout, {
            let mut cmd = Command::new(&self.settings.bin);
            cmd.arg("exec")
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .output()
        })
        .await;

        let events = match output {
            Err(_) => vec![
                ProviderEvent::Error {
                    message: self.error(
                        "codex-cli: turn timed out",
                        format!("no result within {:?}", self.settings.turn_timeout),
                    ),
                },
                ProviderEvent::Done,
            ],
            Ok(Err(e)) => vec![
                ProviderEvent::Error {
                    message: self.error("codex-cli: failed to run", e),
                },
                ProviderEvent::Done,
            ],
            Ok(Ok(out)) => {
                let stderr = String::from_utf8_lossy(&out.stderr).to_string();
                if !out.status.success() {
                    vec![
                        ProviderEvent::Error {
                            message: self.error(
                                &format!("codex-cli: exited with {}", out.status),
                                stderr.trim().to_string(),
                            ),
                        },
                        ProviderEvent::Done,
                    ]
                } else {
                    match tokio::fs::read_to_string(oneshot_file()).await {
                        Ok(text) if !text.trim().is_empty() => vec![
                            ProviderEvent::Text {
                                delta: text.trim_end().to_string(),
                            },
                            ProviderEvent::Done,
                        ],
                        _ => vec![
                            ProviderEvent::Error {
                                message: self.error(
                                    "codex-cli: no last message",
                                    format!("{} absent or empty", oneshot_file()),
                                ),
                            },
                            ProviderEvent::Done,
                        ],
                    }
                }
            }
        };
        // Sessionless by design (no thread id without `--json`).
        self.clear_thread().await;
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

#[async_trait]
impl Provider for CodexCodeProvider {
    fn name(&self) -> &'static str {
        "codex-cli"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            // Items, not token-level deltas: text arrives whole per completed
            // item (probed) — the display is stream-ordered but turn-grain.
            // One-shot buffers the whole turn.
            streaming: self.settings.transport == Transport::Items,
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

    #[test]
    fn oneshot_uses_the_output_file_and_argv_prompt() {
        let mut s = settings();
        s.transport = Transport::OneShot;
        let args = build_args(&s, &plan(SessionAction::None));
        assert!(args
            .windows(2)
            .any(|w| w == ["--output-last-message", oneshot_file()]));
        assert!(!args.contains(&"--json".to_string()));
        assert_eq!(args.last().unwrap(), "hi");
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

    /// `app_server = true` selects the JSON wire by itself, but any exec-only
    /// knob set alongside it is rejected: the resident child's protocol has no
    /// counterpart for them (per DESIGN §7 item 4). Every gate name is pinned
    /// individually — `transport`, `skip_git_repo_check`,
    /// `bypass_sandbox_and_approvals`, `add_dir`, `extra_args` — and empty
    /// vecs stay legal (the gate reads contents, not `presence`).
    #[test]
    fn app_server_flag_selects_the_json_wire_and_rejects_exec_only_knobs() {
        let alone = Settings::from_entry(
            &ProviderEntry {
                app_server: Some(true),
                ..Default::default()
            },
            PathBuf::from("codex"),
        )
        .unwrap();
        assert_eq!(alone.transport, Transport::AppServer);

        // Each exec-only knob conflicts with the flag *by name*, one at a
        // time (`transport` counts whenever both spellings appear together):
        // the message must single out the exact offender.
        let conflicts: Vec<(&str, ProviderEntry)> = vec![
            (
                "transport",
                ProviderEntry {
                    app_server: Some(true),
                    transport: Some("items".into()),
                    ..Default::default()
                },
            ),
            (
                "skip_git_repo_check",
                ProviderEntry {
                    app_server: Some(true),
                    skip_git_repo_check: Some(true),
                    ..Default::default()
                },
            ),
            (
                "bypass_sandbox_and_approvals",
                ProviderEntry {
                    app_server: Some(true),
                    bypass_sandbox_and_approvals: Some(true),
                    ..Default::default()
                },
            ),
            (
                "add_dir",
                ProviderEntry {
                    app_server: Some(true),
                    add_dir: Some(vec![".".into()]),
                    ..Default::default()
                },
            ),
            (
                "extra_args",
                ProviderEntry {
                    app_server: Some(true),
                    extra_args: Some(vec!["-c".into(), "model=whatever".into()]),
                    ..Default::default()
                },
            ),
        ];
        for (name, entry) in conflicts {
            let err = Settings::from_entry(&entry, PathBuf::from("codex")).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("conflicts"), "{msg}");
            assert!(msg.contains(name), "expected {name} named: {msg}");
        }

        // Empty vecs are inert: explicitly-empty `add_dir`/`extra_args` are
        // not a conflict (the gate checks `is_some_and(|v| !v.is_empty())`).
        let empties = Settings::from_entry(
            &ProviderEntry {
                app_server: Some(true),
                add_dir: Some(Vec::new()),
                extra_args: Some(Vec::new()),
                ..Default::default()
            },
            PathBuf::from("codex"),
        )
        .unwrap();
        assert_eq!(empties.transport, Transport::AppServer);
    }

    /// The other spelling of the same wire — `transport = "app-server"` with
    /// no `app_server = true` — hits the identical gate: every exec-only knob
    /// is rejected by name, and the message names both spellings so the
    /// config error is legible however the wire was selected.
    #[test]
    fn app_server_transport_spelling_hits_the_same_exec_only_gate() {
        let alone = Settings::from_entry(
            &ProviderEntry {
                transport: Some("app-server".into()),
                ..Default::default()
            },
            PathBuf::from("codex"),
        )
        .unwrap();
        assert_eq!(alone.transport, Transport::AppServer);

        // The same five offenders, one at a time, under the other spelling.
        let conflicts: Vec<(&str, ProviderEntry)> = vec![
            (
                "transport",
                ProviderEntry {
                    transport: Some("items".into()),
                    app_server: Some(true),
                    ..Default::default()
                },
            ),
            (
                "skip_git_repo_check",
                ProviderEntry {
                    transport: Some("app-server".into()),
                    skip_git_repo_check: Some(true),
                    ..Default::default()
                },
            ),
            (
                "bypass_sandbox_and_approvals",
                ProviderEntry {
                    transport: Some("app-server".into()),
                    bypass_sandbox_and_approvals: Some(true),
                    ..Default::default()
                },
            ),
            (
                "add_dir",
                ProviderEntry {
                    transport: Some("app-server".into()),
                    add_dir: Some(vec![".".into()]),
                    ..Default::default()
                },
            ),
            (
                "extra_args",
                ProviderEntry {
                    transport: Some("app-server".into()),
                    extra_args: Some(vec!["-c".into(), "model=whatever".into()]),
                    ..Default::default()
                },
            ),
        ];
        for (name, entry) in conflicts {
            let err = Settings::from_entry(&entry, PathBuf::from("codex")).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("conflicts"), "{msg}");
            assert!(msg.contains(name), "expected {name} named: {msg}");
            // The error names both spellings of the wire.
            assert!(msg.contains("app_server = true"), "{msg}");
            assert!(msg.contains("app-server"), "{msg}");
        }

        // The flag spelling alone (no explicit transport) stays legal.
        let flag_only = Settings::from_entry(
            &ProviderEntry {
                app_server: Some(true),
                ..Default::default()
            },
            PathBuf::from("codex"),
        )
        .unwrap();
        assert_eq!(flag_only.transport, Transport::AppServer);
    }

    #[test]
    fn defaults_match_the_documented_ones() {
        let s = Settings::from_entry(&ProviderEntry::default(), PathBuf::from("codex")).unwrap();
        assert_eq!(s.transport, Transport::Items);
        assert_eq!(s.session, SessionMode::Persistent);
        assert_eq!(s.sandbox, "workspace-write");
        assert!(s.skip_git_repo_check);
        assert!(!s.bypass_sandbox_and_approvals);
        assert_eq!(s.turn_timeout, Duration::from_secs(900));
        assert!(s.extra_args.is_empty());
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
            CodexCodeProvider {
                settings,
                context: ProviderContext {
                    config_path: PathBuf::from("/tmp/config.toml"),
                    api_key_env: None,
                    api_key_mask: None,
                },
                resume_id: Mutex::new(None),
                sent: Mutex::new(0),
                current_system: Mutex::new(None),
                server: Mutex::new(None),
                rpc_seq: AtomicU64::new(1),
            }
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

        #[tokio::test]
        async fn oneshot_reads_the_output_file_the_stub_wrote() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(
                dir.path(),
                "cat > .agent-cli-codex-cli-last.txt <<'EOF'\nwhole reply\nEOF",
            );
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            let evs = run_turn(&p, &[user("hi")]).await;
            assert_eq!(super::tests::text_of(&evs), "whole reply");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            // Sessionless by design: no thread survives the one-shot leg.
            assert!(p.resume_id.lock().await.is_none());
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
    }
}
