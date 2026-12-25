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
//!     user's Claude Code settings and account stay available. agent-cli's own
//!     tools cannot be offered either — `claude -p` has no way to accept
//!     external tool definitions short of MCP — so gateway mode is chat-only,
//!     unless `extra_args` names servers with `--mcp-config`.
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

use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::error::Elapsed;
use tokio::time::Instant;

use crate::ai::claude::{handle_frame, ClaudeParseState};
use crate::ai::cli_child;
use crate::ai::opencode::flatten_history;
use crate::ai::{
    join_system, join_user_since, Capabilities, EventStream, Message, Provider, ProviderContext,
    ProviderEvent, ToolSpec,
};
use crate::config::{Config, ConfigSource, ProviderEntry};
use crate::error::{AppError, Result};

const DEFAULT_BIN: &str = "claude";
const DEFAULT_TURN_TIMEOUT_SECS: u64 = 900;
/// Lines of the child's stderr retained for error messages.
const STDERR_TAIL_LINES: usize = 20;
/// How long a child that served its one turn may take to end by itself once
/// its stdin is closed (it still saves the session), before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(3);
/// How long to wait for the rest of an ended child's stderr.
const STDERR_GRACE: Duration = Duration::from_secs(1);

/// Who owns the agent loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Claude Code runs its own tools and keeps its own session.
    Delegation,
    /// `--tools "" --strict-mcp-config`; chat-only.
    Gateway,
}

/// Streaming granularity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transport {
    /// `--include-partial-messages`, token-level deltas.
    Stream,
    /// Whole reply at the end of the turn.
    OneShot,
}

/// Whether Claude Code's session is reused across turns (delegation only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionMode {
    Persistent,
    Ephemeral,
}

/// How the persona reaches Claude Code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SystemPromptMode {
    Append,
    Replace,
}

/// Resolved, validated configuration.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub bin: PathBuf,
    pub model: Option<String>,
    pub mode: Mode,
    pub transport: Transport,
    pub session: SessionMode,
    pub tools: Option<Vec<String>>,
    pub allowed_tools: Option<Vec<String>>,
    pub disallowed_tools: Option<Vec<String>>,
    pub permission_mode: Option<String>,
    pub turn_timeout: Duration,
    pub max_budget_usd: Option<f64>,
    pub system_prompt_mode: SystemPromptMode,
    pub extra_args: Vec<String>,
}

impl Settings {
    fn from_entry(entry: &ProviderEntry, bin: PathBuf) -> Result<Self> {
        Ok(Self {
            bin,
            model: entry.model.clone(),
            mode: cli_child::parse_enum(
                "claude-cli",
                "mode",
                entry.mode.as_deref(),
                &[("delegation", Mode::Delegation), ("gateway", Mode::Gateway)],
                Mode::Delegation,
            )?,
            transport: cli_child::parse_enum(
                "claude-cli",
                "transport",
                entry.transport.as_deref(),
                &[
                    ("stream", Transport::Stream),
                    ("oneshot", Transport::OneShot),
                ],
                Transport::Stream,
            )?,
            session: cli_child::parse_enum(
                "claude-cli",
                "session",
                entry.session.as_deref(),
                &[
                    ("persistent", SessionMode::Persistent),
                    ("ephemeral", SessionMode::Ephemeral),
                ],
                SessionMode::Persistent,
            )?,
            tools: entry.tools.clone(),
            allowed_tools: entry.allowed_tools.clone(),
            disallowed_tools: entry.disallowed_tools.clone(),
            permission_mode: entry.permission_mode.clone(),
            turn_timeout: Duration::from_secs(
                entry.turn_timeout_secs.unwrap_or(DEFAULT_TURN_TIMEOUT_SECS),
            ),
            max_budget_usd: entry.max_budget_usd,
            system_prompt_mode: cli_child::parse_enum(
                "claude-cli",
                "system_prompt_mode",
                entry.system_prompt_mode.as_deref(),
                &[
                    ("append", SystemPromptMode::Append),
                    ("replace", SystemPromptMode::Replace),
                ],
                SystemPromptMode::Append,
            )?,
            extra_args: entry.extra_args.clone().unwrap_or_default(),
        })
    }

    /// True when one child process serves every turn of the conversation.
    pub(crate) fn resident(&self) -> bool {
        self.mode == Mode::Delegation
            && self.transport == Transport::Stream
            && self.session == SessionMode::Persistent
    }

    /// True when Claude Code holds the history and only new messages are sent.
    fn incremental(&self) -> bool {
        self.mode == Mode::Delegation && self.session == SessionMode::Persistent
    }

    /// True when `--include-partial-messages` is in effect, i.e. assistant
    /// text arrives as deltas. Without it the `result` line carries the text.
    fn partial_messages(&self) -> bool {
        self.transport == Transport::Stream
    }
}

/// Which session flag the turn carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionAction {
    /// No session flag (resident child, or a stateless turn).
    None,
    /// `--session-id <uuid>` — a one-shot turn that starts a session.
    New(String),
    /// `--resume <uuid>` — later turns of the same session.
    Resume(String),
}

/// What varies per turn.
#[derive(Debug, Clone)]
pub(crate) struct TurnPlan {
    pub system_prompt: Option<String>,
    pub session: SessionAction,
}

/// Build the child's argument vector. Pure: no I/O, so the flag set of every
/// mode/transport combination is unit-testable. The prompt is not part of it:
/// it goes to stdin in every combination.
///
/// Flag order is fixed (and asserted by tests) so that changes are visible in
/// diffs: `-p`, output format, streaming flags, input format, model, system
/// prompt, tool policy, permission mode, session flags, budget, `extra_args`.
pub(crate) fn build_args(s: &Settings, plan: &TurnPlan) -> Vec<String> {
    // stream-json output under --print is rejected without --verbose.
    let mut a: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose"]
        .map(String::from)
        .to_vec();
    if s.partial_messages() {
        a.push("--include-partial-messages".into());
    }
    a.push("--input-format".into());
    a.push("stream-json".into());

    if let Some(model) = &s.model {
        a.push("--model".into());
        a.push(model.clone());
    }

    if let Some(sys) = &plan.system_prompt {
        if !sys.is_empty() {
            a.push(match s.system_prompt_mode {
                SystemPromptMode::Append => "--append-system-prompt".into(),
                SystemPromptMode::Replace => "--system-prompt".into(),
            });
            a.push(sys.clone());
        }
    }

    match s.mode {
        // Gateway runs without tools; the configured tool policy is
        // deliberately ignored so the two cannot half-overlap.
        Mode::Gateway => push_tools(&mut a, "", &s.extra_args),
        Mode::Delegation => {
            if let Some(tools) = &s.tools {
                push_tools(&mut a, &tools.join(","), &s.extra_args);
            }
            if let Some(tools) = &s.allowed_tools {
                a.push("--allowed-tools".into());
                a.push(tools.join(","));
            }
            if let Some(tools) = &s.disallowed_tools {
                a.push("--disallowed-tools".into());
                a.push(tools.join(","));
            }
            if let Some(pm) = &s.permission_mode {
                a.push("--permission-mode".into());
                a.push(pm.clone());
            }
        }
    }

    match &plan.session {
        SessionAction::New(id) => {
            a.push("--session-id".into());
            a.push(id.clone());
        }
        SessionAction::Resume(id) => {
            a.push("--resume".into());
            a.push(id.clone());
        }
        SessionAction::None => {
            // A stateless turn must not leave a session behind: without this
            // every gateway turn would persist a one-message conversation.
            if !s.incremental() {
                a.push("--no-session-persistence".into());
            }
        }
    }

    if let Some(budget) = s.max_budget_usd {
        a.push("--max-budget-usd".into());
        a.push(budget.to_string());
    }

    a.extend(s.extra_args.iter().cloned());
    a
}

/// Push `--tools`, and `--strict-mcp-config` when the list is empty: `--tools`
/// governs the built-in tools only, so "no tools" also has to shut out the MCP
/// servers Claude Code would load by itself.
///
/// Servers named with `--mcp-config` in `extra_args` stay available, in either
/// mode: `extra_args` is passed on verbatim, and naming a server there is the
/// user's explicit choice. Claude Code runs their tools itself.
fn push_tools(a: &mut Vec<String>, tools: &str, extra_args: &[String]) {
    const STRICT_MCP: &str = "--strict-mcp-config";
    a.push("--tools".into());
    a.push(tools.into());
    if tools.is_empty() && !extra_args.iter().any(|arg| arg == STRICT_MCP) {
        a.push(STRICT_MCP.into());
    }
}

/// Parser state carried across the lines of one turn.
#[derive(Default)]
pub(crate) struct LineState {
    claude: ClaudeParseState,
    /// The first line that was not JSON: the only explanation there is when
    /// the child ends without a result and without a word on stderr.
    stray: Option<String>,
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

/// Map one stdout line of `claude` to agent-cli events.
///
/// `partial` reflects `--include-partial-messages`: when set, the text arrives
/// as `stream_event` deltas; otherwise it is taken from the `result` line. The
/// `assistant` message repeats it and is never a source, to avoid emitting the
/// text twice.
pub(crate) fn map_line(line: &str, st: &mut LineState, partial: bool) -> LineOutcome {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return LineOutcome::empty();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(v) => map_value(&v, st, partial),
        Err(e) => {
            // A stray non-JSON line (a warning, a banner) must not kill a turn.
            tracing::debug!(target: "agent_cli::ai::claude_code", error = %e, line = %trimmed, "unparsable line ignored");
            st.stray.get_or_insert_with(|| excerpt(trimmed));
            LineOutcome::empty()
        }
    }
}

pub(crate) fn map_value(v: &Value, st: &mut LineState, partial: bool) -> LineOutcome {
    let mut events = Vec::new();
    match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
        // Anthropic SSE, wrapped. Reuse the Claude parser for text/thinking
        // deltas; drop its Done (message_stop ends a message, not a turn —
        // a delegation turn contains several) and its ToolUse (see below).
        "stream_event" => {
            if let Some(event) = v.get("event") {
                let outcome = handle_frame(&event.to_string(), &mut st.claude);
                for ev in outcome.events {
                    if matches!(
                        ev,
                        ProviderEvent::Text { .. } | ProviderEvent::Thinking { .. }
                    ) {
                        events.push(ev);
                    }
                }
            }
        }
        "assistant" => {
            for block in blocks(v) {
                // NEVER converted to ProviderEvent::ToolUse: Claude Code has
                // already executed it, so handing it to the agent loop would
                // run the same command a second time.
                if block.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                    tracing::debug!(
                        target: "agent_cli::ai::claude_code",
                        tool = block.get("name").and_then(|n| n.as_str()).unwrap_or(""),
                        "tool executed by Claude Code"
                    );
                }
            }
        }
        // Echo of a tool result Claude Code produced for itself.
        "user" => {
            tracing::debug!(target: "agent_cli::ai::claude_code", "tool result echo");
        }
        "result" => {
            if let Some(message) = result_error(v) {
                events.push(ProviderEvent::Error { message });
            } else if !partial {
                if let Some(text) = v.get("result").and_then(|r| r.as_str()) {
                    events.push(ProviderEvent::Text {
                        delta: text.to_string(),
                    });
                }
            }
            tracing::debug!(
                target: "agent_cli::ai::claude_code",
                cost_usd = v.get("total_cost_usd").and_then(|c| c.as_f64()).unwrap_or(0.0),
                num_turns = v.get("num_turns").and_then(|n| n.as_u64()).unwrap_or(0),
                "turn complete"
            );
            events.push(ProviderEvent::Done);
            return LineOutcome {
                events,
                turn_done: true,
            };
        }
        // system / rate_limit_event / anything a later release adds.
        _ => {}
    }
    LineOutcome {
        events,
        turn_done: false,
    }
}

/// The message of a failed `result` line, `None` for a successful one. The
/// text is in `result` or, when the turn did not get as far as a reply, in
/// `errors[]`; the subtype is what remains when both are empty.
fn result_error(v: &Value) -> Option<String> {
    let subtype = v.get("subtype").and_then(|s| s.as_str()).unwrap_or("");
    let failed = v.get("is_error").and_then(|e| e.as_bool()).unwrap_or(false)
        || subtype.starts_with("error");
    if !failed {
        return None;
    }
    let errors = v.get("errors").and_then(|e| e.as_array());
    let mut parts: Vec<String> = Vec::new();
    for item in v
        .get("result")
        .into_iter()
        .chain(errors.into_iter().flatten())
    {
        let text = match item {
            Value::Null => continue,
            Value::String(s) => s.trim().to_string(),
            other => other.to_string(),
        };
        if !text.is_empty() && !parts.contains(&text) {
            parts.push(text);
        }
    }
    Some(match (parts.is_empty(), subtype.is_empty()) {
        (false, _) => parts.join("\n"),
        (true, false) => subtype.to_string(),
        (true, true) => "claude reported an error".to_string(),
    })
}

/// Whether `text` says that the session named by `--resume` does not exist.
fn is_lost_session(text: &str) -> bool {
    text.contains("No conversation found")
}

fn blocks(v: &Value) -> &[Value] {
    v.get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}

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

/// The child's piped ends, plus a background drain of stderr.
struct ChildParts {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr_tail: Arc<StdMutex<VecDeque<String>>>,
    stderr_task: Option<JoinHandle<()>>,
}

fn spawn(settings: &Settings, args: &[String]) -> Result<ChildParts> {
    let mut cmd = Command::new(&settings.bin);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Guarantees no orphan survives agent-cli exiting or the provider
        // being dropped mid-turn.
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| {
        AppError::provider(
            "claude-cli",
            format!("failed to spawn {}: {e}", settings.bin.display()),
        )
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| AppError::provider("claude-cli", "child stdin unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::provider("claude-cli", "child stdout unavailable"))?;
    let stderr_tail = Arc::new(StdMutex::new(VecDeque::new()));
    let stderr_task = child.stderr.take().map(|stderr| {
        let tail = Arc::clone(&stderr_tail);
        // Drained continuously: an undrained pipe would block the child once
        // the buffer fills, and the tail is what error messages quote.
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(mut t) = tail.lock() {
                    if t.len() == STDERR_TAIL_LINES {
                        t.pop_front();
                    }
                    t.push_back(line);
                }
            }
        })
    });
    Ok(ChildParts {
        child,
        stdin,
        stdout: BufReader::new(stdout).lines(),
        stderr_tail,
        stderr_task,
    })
}

/// Wait for a child whose stdin is closed to end by itself, and kill it after
/// [`EXIT_GRACE`]. Its remaining output is read and dropped, because a full
/// pipe would keep it from ending.
async fn finish_child(
    child: &mut Child,
    stdout: &mut Lines<BufReader<ChildStdout>>,
) -> Option<ExitStatus> {
    let ended = tokio::time::timeout(EXIT_GRACE, async {
        let drained = async {
            while let Ok(Some(_)) = stdout.next_line().await {}
            std::future::pending::<()>().await
        };
        tokio::select! {
            status = child.wait() => status.ok(),
            _ = drained => None,
        }
    })
    .await;
    if ended.is_err() {
        let _ = child.start_kill();
    }
    ended.ok().flatten()
}

fn tail_text(tail: &Arc<StdMutex<VecDeque<String>>>) -> String {
    tail.lock()
        .map(|t| t.iter().cloned().collect::<Vec<_>>().join("\n"))
        .unwrap_or_default()
}

/// A resident child serving every turn (delegation + stream + persistent).
struct Session {
    parts: ChildParts,
    /// History entries already delivered to the child.
    sent: usize,
    /// System prompt the child was spawned with; a change forces a respawn.
    system: Option<String>,
}

/// The session a one-shot delegation turn can `--resume`.
struct Resumable {
    id: String,
    /// System prompt the session was started with. Another one (a new persona,
    /// a history compaction) starts a session of its own, as it does for the
    /// resident child.
    system: Option<String>,
}

/// What came first while a turn is served.
enum Step {
    /// The prompt is written, or could not be.
    Written(ChildStdin, std::io::Result<()>),
    Line(std::result::Result<std::io::Result<Option<String>>, Elapsed>),
}

pub struct ClaudeCodeProvider {
    pub(crate) settings: Settings,
    context: ProviderContext,
    session: Mutex<Option<Session>>,
    /// One-shot delegation: the session to `--resume`. Recorded only once a
    /// turn in it succeeded, and forgotten when Claude Code does not know it.
    resume: Mutex<Option<Resumable>>,
}

impl ClaudeCodeProvider {
    pub fn from_config(cfg: &Config, source: &ConfigSource) -> Result<Self> {
        // An absent [provider.claude-cli] section is fine: every key has a
        // default, and the backend needs no credentials of its own.
        let entry = cfg.provider.claude_code.clone().unwrap_or_default();
        let bin = resolve_bin(entry.bin.as_deref().unwrap_or(DEFAULT_BIN))?;
        let settings = Settings::from_entry(&entry, bin)?;
        Ok(Self {
            settings,
            context: ProviderContext::new(source, None, None),
            session: Mutex::new(None),
            resume: Mutex::new(None),
        })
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
    async fn plan_for_child(&self, messages: &[Message]) -> Result<(TurnPlan, String)> {
        let system = join_system(messages);
        if self.settings.incremental() {
            // Delegation + oneshot + persistent: Claude Code holds the
            // transcript; carry it across processes with --session-id/--resume.
            let last = last_user(messages).ok_or_else(|| {
                AppError::provider("claude-cli", "no user message to send".to_string())
            })?;
            let resume = self.resume.lock().await;
            let (session, text) = match resume.as_ref().filter(|r| r.system == system) {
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
                },
                text,
            ))
        } else {
            let (sys, body) = flatten_history(messages);
            Ok((
                TurnPlan {
                    system_prompt: sys.or(system),
                    session: SessionAction::None,
                },
                body,
            ))
        }
    }

    /// One child per turn: every combination but the resident one. The child
    /// belongs to the stream, so dropping the stream (a cancelled turn) kills
    /// it.
    async fn per_turn_stream(&self, messages: &[Message]) -> Result<EventStream<'_>> {
        let (plan, text) = self.plan_for_child(messages).await?;
        let args = build_args(&self.settings, &plan);
        let parts = spawn(&self.settings, &args)?;
        let deadline = Instant::now() + self.settings.turn_timeout;
        let partial = self.settings.partial_messages();
        let stream = async_stream::stream! {
            let ChildParts { mut child, mut stdin, mut stdout, stderr_tail, stderr_task } = parts;
            let mut st = LineState::default();
            // Written while the output is being read: a prompt larger than the
            // pipe would otherwise wait for a child that waits for us.
            let mut write = Some(Box::pin(async move {
                let written = send_user_line(&mut stdin, &text).await;
                Step::Written(stdin, written)
            }));
            // Kept open until the result: whether an earlier end of input lets
            // the turn complete is not known.
            let mut open_stdin = None;
            let mut write_error = None;
            loop {
                let step = tokio::select! {
                    written = async {
                        match write.as_mut() {
                            Some(w) => w.await,
                            None => std::future::pending().await,
                        }
                    } => written,
                    line = tokio::time::timeout_at(deadline, stdout.next_line()) => Step::Line(line),
                };
                let line = match step {
                    Step::Written(stdin, written) => {
                        write = None;
                        match written {
                            Ok(()) => open_stdin = Some(stdin),
                            // The child stopped reading. What it has to say
                            // about that is still on its way.
                            Err(e) => write_error = Some(e),
                        }
                        continue;
                    }
                    Step::Line(line) => line,
                };
                match line {
                    Err(_) => {
                        let _ = child.start_kill();
                        yield ProviderEvent::Error {
                            message: self.error("claude-cli: turn timed out", format!("no result within {:?}", self.settings.turn_timeout)),
                        };
                        yield ProviderEvent::Done;
                        return;
                    }
                    Ok(Err(e)) => {
                        yield ProviderEvent::Error { message: self.error("claude-cli: read failed", e) };
                        yield ProviderEvent::Done;
                        return;
                    }
                    Ok(Ok(None)) => {
                        // stdout closed without a result line.
                        drop(write.take());
                        drop(open_stdin.take());
                        let status = finish_child(&mut child, &mut stdout).await;
                        if let Some(task) = stderr_task {
                            let _ = tokio::time::timeout(STDERR_GRACE, task).await;
                        }
                        let mut detail = format!(
                            "exit {} {}",
                            status.map(|s| s.to_string()).unwrap_or_else(|| "unknown".into()),
                            tail_text(&stderr_tail)
                        );
                        if let Some(stray) = &st.stray {
                            detail.push_str(&format!("\n  could not parse: {stray}"));
                        }
                        if let Some(e) = write_error {
                            detail.push_str(&format!("\n  sending the prompt failed: {e}"));
                        }
                        self.note_failure(&plan, &detail).await;
                        yield ProviderEvent::Error {
                            message: self.error("claude-cli: ended without a result", detail),
                        };
                        yield ProviderEvent::Done;
                        return;
                    }
                    Ok(Ok(Some(line))) => {
                        let outcome = map_line(&line, &mut st, partial);
                        if !outcome.turn_done {
                            for ev in outcome.events { yield ev; }
                            continue;
                        }
                        let failure = outcome.events.iter().find_map(|ev| match ev {
                            ProviderEvent::Error { message } => Some(message.clone()),
                            _ => None,
                        });
                        match failure {
                            Some(message) => self.note_failure(&plan, &message).await,
                            None => self.note_success(&plan).await,
                        }
                        // `Done` waits until the child has ended: the stream is
                        // dropped after it, which would cut off the child's
                        // saving of the session.
                        for ev in outcome.events {
                            if !matches!(ev, ProviderEvent::Done) { yield ev; }
                        }
                        drop(write.take());
                        drop(open_stdin.take());
                        finish_child(&mut child, &mut stdout).await;
                        yield ProviderEvent::Done;
                        return;
                    }
                }
            }
        };
        Ok(Box::pin(stream))
    }

    /// A turn succeeded: the session it started can be resumed from now on.
    async fn note_success(&self, plan: &TurnPlan) {
        if let SessionAction::New(id) = &plan.session {
            *self.resume.lock().await = Some(Resumable {
                id: id.clone(),
                system: plan.system_prompt.clone(),
            });
        }
    }

    /// A turn failed: forget the session when Claude Code no longer has it, so
    /// that the next turn starts a new one with the whole conversation.
    async fn note_failure(&self, plan: &TurnPlan, message: &str) {
        if matches!(plan.session, SessionAction::Resume(_)) && is_lost_session(message) {
            *self.resume.lock().await = None;
        }
    }

    /// One resident child for the whole conversation, fed a JSON line per turn.
    async fn resident_turn(&self, messages: &[Message]) -> Result<EventStream<'_>> {
        let system = join_system(messages);
        let mut guard = self.session.lock().await;

        // Respawn when the child never existed, has exited, or the persona
        // changed (the system prompt is fixed at spawn time).
        let stale = match guard.as_mut() {
            None => true,
            Some(s) => s.system != system || s.parts.child.try_wait().ok().flatten().is_some(),
        };
        if stale {
            *guard = None;
            let plan = TurnPlan {
                system_prompt: system.clone(),
                session: SessionAction::None,
            };
            let args = build_args(&self.settings, &plan);
            let parts = spawn(&self.settings, &args)?;
            *guard = Some(Session {
                parts,
                sent: 0,
                system: system.clone(),
            });
        }

        let session = guard.as_mut().expect("session present");
        let text = join_user_since(messages, session.sent);
        let text = if text.is_empty() {
            last_user(messages).ok_or_else(|| {
                AppError::provider("claude-cli", "no user message to send".to_string())
            })?
        } else {
            text
        };
        session.sent = messages.len();

        if let Err(e) = send_user_line(&mut session.parts.stdin, &text).await {
            let msg = self.error("claude-cli: failed to send the turn", e);
            *guard = None;
            return Err(AppError::provider("claude-cli", msg));
        }

        let deadline = Instant::now() + self.settings.turn_timeout;
        let stream = async_stream::stream! {
            // The guard rides along with the stream: one turn at a time per
            // provider, which is what one-process-one-agent already implies.
            let mut guard = guard;
            let mut st = LineState::default();
            loop {
                let session = match guard.as_mut() {
                    Some(s) => s,
                    None => {
                        yield ProviderEvent::Done;
                        return;
                    }
                };
                match tokio::time::timeout_at(deadline, session.parts.stdout.next_line()).await {
                    Err(_) => {
                        let _ = session.parts.child.start_kill();
                        *guard = None;
                        yield ProviderEvent::Error {
                            message: self.error("claude-cli: turn timed out", format!("no result within {:?}", self.settings.turn_timeout)),
                        };
                        yield ProviderEvent::Done;
                        return;
                    }
                    Ok(Err(e)) => {
                        *guard = None;
                        yield ProviderEvent::Error { message: self.error("claude-cli: read failed", e) };
                        yield ProviderEvent::Done;
                        return;
                    }
                    Ok(Ok(None)) => {
                        let tail = tail_text(&session.parts.stderr_tail);
                        let status = session.parts.child.wait().await.ok();
                        *guard = None;
                        yield ProviderEvent::Error {
                            message: self.error(
                                "claude-cli: child exited",
                                format!(
                                    "exit {} {tail}",
                                    status.map(|s| s.to_string()).unwrap_or_else(|| "unknown".into())
                                ),
                            ),
                        };
                        yield ProviderEvent::Done;
                        return;
                    }
                    Ok(Ok(Some(line))) => {
                        let outcome = map_line(&line, &mut st, true);
                        for ev in outcome.events { yield ev; }
                        if outcome.turn_done { return; }
                    }
                }
            }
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

/// Write the prompt as one line of JSON; the newline is what makes the child
/// take it up.
async fn send_user_line(stdin: &mut ChildStdin, text: &str) -> std::io::Result<()> {
    let line = format!("{}\n", user_line(text));
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await
}

/// The prompt that starts a new session: the user's words as they are as long
/// as nothing has been answered yet, otherwise the labelled transcript.
fn whole_conversation(messages: &[Message]) -> String {
    let answered = messages
        .iter()
        .any(|m| !matches!(m, Message::System { .. } | Message::User { .. }));
    if answered {
        flatten_history(messages).1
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

fn excerpt(s: &str) -> String {
    s.chars().take(200).collect()
}

#[async_trait]
impl Provider for ClaudeCodeProvider {
    fn name(&self) -> &'static str {
        "claude-cli"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: self.settings.transport == Transport::Stream,
            // Tools exist only in delegation mode — and they are Claude Code's
            // own, executed inside it.
            tool_use: self.settings.mode == Mode::Delegation,
            thinking: self.settings.transport == Transport::Stream,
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
        // `_tools` is unused by design: `claude -p` accepts no external tool
        // definitions (see the module header), so agent-cli's registry cannot
        // be offered to it in either mode.
        if self.settings.resident() {
            self.resident_turn(messages).await
        } else {
            self.per_turn_stream(messages).await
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
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            bin: PathBuf::from("/usr/bin/claude"),
            model: None,
            mode: Mode::Delegation,
            transport: Transport::Stream,
            session: SessionMode::Persistent,
            tools: None,
            allowed_tools: None,
            disallowed_tools: None,
            permission_mode: None,
            turn_timeout: Duration::from_secs(900),
            max_budget_usd: None,
            system_prompt_mode: SystemPromptMode::Append,
            extra_args: Vec::new(),
        }
    }

    fn plan() -> TurnPlan {
        TurnPlan {
            system_prompt: None,
            session: SessionAction::None,
        }
    }

    #[test]
    fn resident_only_for_delegation_stream_persistent() {
        let mut s = settings();
        assert!(s.resident());
        s.session = SessionMode::Ephemeral;
        assert!(!s.resident());
        let mut s = settings();
        s.transport = Transport::OneShot;
        assert!(!s.resident());
        let mut s = settings();
        s.mode = Mode::Gateway;
        assert!(!s.resident());
    }

    #[test]
    fn delegation_stream_args_are_bidirectional_json() {
        let args = build_args(&settings(), &plan());
        assert_eq!(
            args,
            vec![
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--input-format",
                "stream-json",
            ]
        );
    }

    #[test]
    fn oneshot_args_are_bidirectional_json_without_partial_messages() {
        let mut s = settings();
        s.transport = Transport::OneShot;
        let mut p = plan();
        p.session = SessionAction::New("11111111-2222-4333-8444-555555555555".into());
        let args = build_args(&s, &p);
        assert_eq!(
            args,
            vec![
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--input-format",
                "stream-json",
                "--session-id",
                "11111111-2222-4333-8444-555555555555",
            ]
        );
    }

    #[test]
    fn resume_replaces_session_id_on_later_turns() {
        let mut s = settings();
        s.transport = Transport::OneShot;
        let mut p = plan();
        p.session = SessionAction::Resume("abc".into());
        let args = build_args(&s, &p);
        assert!(!args.contains(&"--session-id".to_string()));
        // Nothing follows the session: the prompt is not an argument.
        assert!(args.ends_with(&["--resume".to_string(), "abc".to_string()]));
    }

    #[test]
    fn gateway_disables_tools_and_session_persistence() {
        let mut s = settings();
        s.mode = Mode::Gateway;
        // A configured tool policy is ignored in gateway mode.
        s.tools = Some(vec!["Bash".into()]);
        let args = build_args(&s, &plan());
        let joined = args.join(" ");
        assert!(args.windows(2).any(|w| w == ["--tools", ""]));
        assert!(joined.contains("--no-session-persistence"));
        assert!(!joined.contains("--tools Bash"));
        assert_eq!(
            args,
            vec![
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--input-format",
                "stream-json",
                "--tools",
                "",
                "--strict-mcp-config",
                "--no-session-persistence",
            ]
        );
    }

    #[test]
    fn no_tools_also_shuts_out_mcp_servers() {
        let tail = |tools: Option<Vec<&str>>, extra: &[&str]| {
            let mut s = settings();
            s.tools = tools.map(|t| t.into_iter().map(String::from).collect());
            s.extra_args = extra.iter().map(|a| a.to_string()).collect();
            // The first seven are the JSON flags every resident child gets.
            build_args(&s, &plan()).split_off(7)
        };
        assert_eq!(
            tail(Some(vec![]), &[]),
            ["--tools", "", "--strict-mcp-config"]
        );
        assert_eq!(
            tail(Some(vec![""]), &[]),
            ["--tools", "", "--strict-mcp-config"]
        );
        assert_eq!(tail(Some(vec!["Read"]), &[]), ["--tools", "Read"]);
        assert!(tail(None, &[]).is_empty());
        // The user's own servers are passed on behind it.
        assert_eq!(
            tail(Some(vec![]), &["--mcp-config", "my.json"]),
            [
                "--tools",
                "",
                "--strict-mcp-config",
                "--mcp-config",
                "my.json"
            ]
        );
    }

    #[test]
    fn strict_mcp_config_is_not_repeated() {
        for mode in [Mode::Gateway, Mode::Delegation] {
            let mut s = settings();
            s.mode = mode;
            s.tools = Some(Vec::new());
            s.extra_args = vec!["--strict-mcp-config".into()];
            let args = build_args(&s, &plan());
            let count = args.iter().filter(|a| *a == "--strict-mcp-config").count();
            assert_eq!(count, 1, "{args:?}");
        }
    }

    #[test]
    fn delegation_tool_policy_is_forwarded() {
        let mut s = settings();
        s.tools = Some(vec!["Bash".into(), "Read".into()]);
        s.allowed_tools = Some(vec!["Bash(git *)".into()]);
        s.disallowed_tools = Some(vec!["WebFetch".into()]);
        s.permission_mode = Some("acceptEdits".into());
        let args = build_args(&s, &plan());
        assert!(args.windows(2).any(|w| w == ["--tools", "Bash,Read"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--allowed-tools", "Bash(git *)"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--disallowed-tools", "WebFetch"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--permission-mode", "acceptEdits"]));
    }

    #[test]
    fn model_budget_and_extra_args_are_forwarded_in_order() {
        let mut s = settings();
        s.model = Some("opus".into());
        s.max_budget_usd = Some(0.5);
        s.extra_args = vec!["--add-dir".into(), "/tmp".into()];
        let args = build_args(&s, &plan());
        assert!(args.windows(2).any(|w| w == ["--model", "opus"]));
        assert!(args.windows(2).any(|w| w == ["--max-budget-usd", "0.5"]));
        let dir = args.iter().position(|a| a == "--add-dir").unwrap();
        assert_eq!(args[dir + 1], "/tmp");
        assert_eq!(args.len(), dir + 2);
    }

    #[test]
    fn system_prompt_mode_selects_the_flag() {
        let mut p = plan();
        p.system_prompt = Some("be terse".into());
        let args = build_args(&settings(), &p);
        assert!(args
            .windows(2)
            .any(|w| w == ["--append-system-prompt", "be terse"]));

        let mut s = settings();
        s.system_prompt_mode = SystemPromptMode::Replace;
        let args = build_args(&s, &p);
        assert!(args
            .windows(2)
            .any(|w| w == ["--system-prompt", "be terse"]));
    }

    #[test]
    fn ephemeral_delegation_does_not_persist_a_session() {
        let mut s = settings();
        s.session = SessionMode::Ephemeral;
        for transport in [Transport::Stream, Transport::OneShot] {
            s.transport = transport;
            let args = build_args(&s, &plan());
            assert!(args.contains(&"--no-session-persistence".to_string()));
        }
    }

    #[test]
    fn every_mode_speaks_json_both_ways() {
        for mode in [Mode::Delegation, Mode::Gateway] {
            for transport in [Transport::Stream, Transport::OneShot] {
                for session in [SessionMode::Persistent, SessionMode::Ephemeral] {
                    let mut s = settings();
                    (s.mode, s.transport, s.session) = (mode, transport, session);
                    let args = build_args(&s, &plan());
                    for pair in [
                        ["--output-format", "stream-json"],
                        ["--input-format", "stream-json"],
                    ] {
                        assert!(args.windows(2).any(|w| w == pair), "{args:?}");
                    }
                    assert!(args.contains(&"--verbose".to_string()), "{args:?}");
                    assert_eq!(
                        args.contains(&"--include-partial-messages".to_string()),
                        transport == Transport::Stream,
                        "{args:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn unknown_enum_values_are_rejected_with_the_accepted_set() {
        let mut entry = ProviderEntry {
            mode: Some("hybrid".into()),
            ..Default::default()
        };
        let err = Settings::from_entry(&entry, PathBuf::from("claude")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("mode"), "{msg}");
        assert!(msg.contains("hybrid"), "{msg}");
        assert!(msg.contains("delegation"), "{msg}");

        entry.mode = None;
        entry.transport = Some("socket".into());
        let err = Settings::from_entry(&entry, PathBuf::from("claude")).unwrap_err();
        assert!(err.to_string().contains("transport"));
    }

    #[test]
    fn defaults_match_the_documented_ones() {
        let s = Settings::from_entry(&ProviderEntry::default(), PathBuf::from("claude")).unwrap();
        assert_eq!(s.mode, Mode::Delegation);
        assert_eq!(s.transport, Transport::Stream);
        assert_eq!(s.session, SessionMode::Persistent);
        assert_eq!(s.system_prompt_mode, SystemPromptMode::Append);
        assert_eq!(s.turn_timeout, Duration::from_secs(900));
        assert!(s.extra_args.is_empty());
    }

    fn events(lines: &[&str], partial: bool) -> (Vec<ProviderEvent>, bool) {
        let mut st = LineState::default();
        let mut out = Vec::new();
        let mut done = false;
        for l in lines {
            let outcome = map_line(l, &mut st, partial);
            out.extend(outcome.events);
            if outcome.turn_done {
                done = true;
                break;
            }
        }
        (out, done)
    }

    fn text_of(evs: &[ProviderEvent]) -> String {
        evs.iter()
            .filter_map(|e| match e {
                ProviderEvent::Text { delta } => Some(delta.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn stream_event_text_deltas_become_text() {
        let (evs, done) = events(
            &[
                r#"{"type":"system","subtype":"init","tools":[]}"#,
                r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#,
                r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"He"}}}"#,
                r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"llo"}}}"#,
                r#"{"type":"result","subtype":"success","is_error":false,"result":"Hello","total_cost_usd":0.002}"#,
            ],
            true,
        );
        assert_eq!(text_of(&evs), "Hello");
        assert!(done);
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
    }

    #[test]
    fn message_stop_does_not_end_the_turn() {
        // A delegation turn contains several messages; only `result` ends it.
        let (evs, done) = events(
            &[
                r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"a"}}}"#,
                r#"{"type":"stream_event","event":{"type":"message_stop"}}"#,
                r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"b"}}}"#,
            ],
            true,
        );
        assert_eq!(text_of(&evs), "ab");
        assert!(!done);
        assert!(!evs.iter().any(|e| matches!(e, ProviderEvent::Done)));
    }

    #[test]
    fn thinking_deltas_are_forwarded() {
        let (evs, _) = events(
            &[
                r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"hmm"}}}"#,
            ],
            true,
        );
        assert!(evs
            .iter()
            .any(|e| matches!(e, ProviderEvent::Thinking { text } if text == "hmm")));
    }

    #[test]
    fn tool_use_never_becomes_a_tool_event() {
        // Claude Code has already executed it; emitting ToolUse would make the
        // agent loop run the same command a second time.
        let (evs, _) = events(
            &[
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}]}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"8"}]}}"#,
            ],
            true,
        );
        assert!(!evs
            .iter()
            .any(|e| matches!(e, ProviderEvent::ToolUse { .. })));
        assert!(evs.is_empty());
    }

    #[test]
    fn text_is_emitted_once_with_and_without_partial_messages() {
        let delta = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hi"}}}"#;
        let assistant =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#;
        let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"hi"}"#;
        let (with_partial, _) = events(&[delta, assistant, result], true);
        assert_eq!(text_of(&with_partial), "hi");
        let (without_partial, _) = events(&[assistant, result], false);
        assert_eq!(text_of(&without_partial), "hi");
    }

    #[test]
    fn oneshot_result_object_yields_text_then_done() {
        let (evs, done) = events(
            &[
                r#"{"type":"result","subtype":"success","is_error":false,"result":"OK","session_id":"s1"}"#,
            ],
            false,
        );
        assert_eq!(text_of(&evs), "OK");
        assert!(done);
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
    }

    #[test]
    fn result_error_yields_error_then_done() {
        let (evs, done) = events(
            &[
                r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"boom"}"#,
            ],
            true,
        );
        assert!(done);
        assert!(matches!(&evs[0], ProviderEvent::Error { message } if message == "boom"));
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
    }

    #[test]
    fn a_failed_result_shows_its_errors() {
        let message = |line: &str| match &events(&[line], true).0[0] {
            ProviderEvent::Error { message } => message.clone(),
            other => panic!("expected an error, got {other:?}"),
        };
        assert_eq!(
            message(
                r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["first","second"]}"#
            ),
            "first\nsecond"
        );
        // Both sources count, without repeating the same text.
        assert_eq!(
            message(
                r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"a","errors":["a","b"]}"#
            ),
            "a\nb"
        );
        // The subtype alone marks a failure, and is the text of last resort.
        assert_eq!(
            message(
                r#"{"type":"result","subtype":"error_max_turns","is_error":false,"errors":[]}"#
            ),
            "error_max_turns"
        );
    }

    #[test]
    fn unknown_and_unparsable_lines_are_ignored() {
        let (evs, done) = events(
            &[
                r#"{"type":"something_new","payload":1}"#,
                "not json at all",
                "",
            ],
            true,
        );
        assert!(evs.is_empty());
        assert!(!done);
    }

    #[test]
    fn new_user_text_sends_only_undelivered_turns() {
        let messages = vec![
            Message::System {
                content: "sys".into(),
            },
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
        // After the first turn the child has seen entries 0..3.
        assert_eq!(join_user_since(&messages, 3), "second");
        assert_eq!(join_user_since(&messages, 4), "");
    }

    #[test]
    fn user_line_is_a_single_json_object() {
        let line = user_line("hello");
        assert!(!line.contains('\n'));
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["type"], "user");
        assert_eq!(v["message"]["role"], "user");
        assert_eq!(v["message"]["content"][0]["text"], "hello");
    }

    #[test]
    fn session_uuid_has_the_shape_claude_requires() {
        let id = new_session_uuid();
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12]
        );
        assert!(id.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
        assert_eq!(&parts[2][0..1], "4");
        assert!(matches!(&parts[3][0..1], "8" | "9" | "a" | "b"));
        assert_ne!(id, new_session_uuid());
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

        /// Write an executable stub that stands in for `claude`.
        fn stub_bin(dir: &std::path::Path, body: &str) -> PathBuf {
            let path = dir.join("claude-stub.sh");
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

        /// Start a turn, retrying while the stub is momentarily unexecutable.
        ///
        /// Tests run in parallel, and a child forked by one test inherits the
        /// still-open write handle another test holds on its own stub for the
        /// instant between `fork` and `exec` — which makes exec fail with
        /// ETXTBSY ("Text file busy"). Only the fixture is racy, never the
        /// provider, so the retry lives here.
        async fn start_turn<'a>(
            p: &'a ClaudeCodeProvider,
            messages: &[Message],
        ) -> EventStream<'a> {
            for _ in 0..50 {
                match p.complete_stream(messages, &[]).await {
                    Ok(stream) => return stream,
                    Err(e) if e.to_string().contains("Text file busy") => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Err(e) => panic!("complete_stream failed: {e}"),
                }
            }
            panic!("stub stayed busy");
        }

        fn provider(bin: PathBuf, tweak: impl FnOnce(&mut Settings)) -> ClaudeCodeProvider {
            let mut settings = super::tests::settings();
            settings.bin = bin;
            tweak(&mut settings);
            ClaudeCodeProvider {
                settings,
                context: ProviderContext {
                    config_path: PathBuf::from("/tmp/config.toml"),
                    api_key_env: None,
                    api_key_mask: None,
                },
                session: Mutex::new(None),
                resume: Mutex::new(None),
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

        /// Run one turn to completion.
        async fn run_turn(p: &ClaudeCodeProvider, messages: &[Message]) -> Vec<ProviderEvent> {
            let mut stream = start_turn(p, messages).await;
            drain(&mut stream).await
        }

        fn assistant(text: &str) -> Message {
            Message::Assistant {
                content: text.into(),
                tool_calls: vec![],
                reasoning_content: None,
            }
        }

        /// A stub that files the arguments and the line on stdin of its n-th
        /// run as `args<n>` and `in<n>`, and goes on with `rest`, where `$n`
        /// is that number.
        fn recording_stub(dir: &std::path::Path, rest: &str) -> PathBuf {
            stub_bin(
                dir,
                &format!(
                    r#"cd '{}'
echo >> runs
n=$(($(wc -l < runs)))
for a in "$@"; do printf '%s\n' "$a"; done > "args$n"
head -n 1 > "in$n"
{rest}"#,
                    dir.display()
                ),
            )
        }

        const OK_RESULT: &str =
            r#"echo '{"type":"result","subtype":"success","is_error":false,"result":"ok"}'"#;

        fn recorded(dir: &std::path::Path, name: &str) -> String {
            std::fs::read_to_string(dir.join(name)).unwrap()
        }

        /// The prompt in a recorded stdin line, which must be one whole line.
        fn prompt_in(dir: &std::path::Path, name: &str) -> String {
            let raw = recorded(dir, name);
            assert!(raw.ends_with('\n'));
            assert_eq!(raw.lines().count(), 1);
            let v: Value = serde_json::from_str(&raw).unwrap();
            v["message"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        }

        /// The value following `flag` in a recorded argument list.
        fn flag_value(dir: &std::path::Path, name: &str, flag: &str) -> Option<String> {
            let args = recorded(dir, name);
            let mut lines = args.lines();
            lines.find(|a| *a == flag)?;
            lines.next().map(str::to_string)
        }

        /// Wait until the process whose number the stub filed as `pid` is gone.
        async fn assert_ends(dir: &std::path::Path) {
            let pid = recorded(dir, "pid").trim().to_string();
            for _ in 0..250 {
                let alive = std::process::Command::new("kill")
                    .args(["-0", &pid])
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success();
                if !alive {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("child {pid} is still running");
        }

        async fn wait_for_file(path: &std::path::Path) {
            for _ in 0..500 {
                if std::fs::metadata(path).is_ok_and(|m| m.len() > 0) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("{} never appeared", path.display());
        }

        /// Every combination that spawns a child per turn.
        const PER_TURN: [(Mode, Transport, SessionMode); 5] = [
            (
                Mode::Delegation,
                Transport::OneShot,
                SessionMode::Persistent,
            ),
            (Mode::Delegation, Transport::OneShot, SessionMode::Ephemeral),
            (Mode::Delegation, Transport::Stream, SessionMode::Ephemeral),
            (Mode::Gateway, Transport::OneShot, SessionMode::Persistent),
            (Mode::Gateway, Transport::Stream, SessionMode::Persistent),
        ];

        #[tokio::test]
        async fn the_prompt_is_a_json_line_on_stdin_in_every_mode() {
            let text = "say \"hi\" \\ 'there'\nsecond line\n日本語の行\t$HOME";
            let resident = (Mode::Delegation, Transport::Stream, SessionMode::Persistent);
            for (mode, transport, session) in PER_TURN.into_iter().chain([resident]) {
                let dir = tempfile::tempdir().unwrap();
                let bin = recording_stub(dir.path(), OK_RESULT);
                let p = provider(bin, |s| {
                    (s.mode, s.transport, s.session) = (mode, transport, session);
                });
                let evs = run_turn(&p, &[user(text)]).await;
                assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
                assert!(!evs.iter().any(|e| matches!(e, ProviderEvent::Error { .. })));
                let expected = if p.settings.incremental() {
                    text.to_string()
                } else {
                    format!("User: {text}")
                };
                assert_eq!(prompt_in(dir.path(), "in1"), expected);
                let args = recorded(dir.path(), "args1");
                assert!(!args.contains("second line"), "{args}");
                assert_eq!(
                    flag_value(dir.path(), "args1", "--input-format").as_deref(),
                    Some("stream-json")
                );
            }
        }

        #[tokio::test]
        async fn stdin_stays_open_until_the_result_and_the_child_ends_by_itself() {
            for (mode, transport, session) in PER_TURN {
                let dir = tempfile::tempdir().unwrap();
                // Descriptor 3, because a background job loses its stdin.
                let bin = recording_stub(
                    dir.path(),
                    r#"exec 3<&0
(cat <&3 > /dev/null; echo > eof) &
sleep 0.3
[ -e eof ] && exit 1
echo '{"type":"result","subtype":"success","is_error":false,"result":"open"}'
wait
sleep 0.2
echo > ended"#,
                );
                let p = provider(bin, |s| {
                    (s.mode, s.transport, s.session) = (mode, transport, session);
                });
                let evs = run_turn(&p, &[user("hi")]).await;
                assert!(
                    !evs.iter().any(|e| matches!(e, ProviderEvent::Error { .. })),
                    "{evs:?}"
                );
                // `Done` came after the child had finished its own ending.
                assert!(dir.path().join("ended").exists());
            }
        }

        #[tokio::test]
        async fn a_child_that_does_not_end_after_its_result_is_killed() {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(
                dir.path(),
                &format!("echo $$ > pid\n{OK_RESULT}\nexec sleep 60"),
            );
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            let evs = run_turn(&p, &[user("hi")]).await;
            assert_eq!(super::tests::text_of(&evs), "ok");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert_ends(dir.path()).await;
        }

        #[tokio::test]
        async fn a_dropped_or_timed_out_turn_kills_its_child() {
            for (mode, transport, session) in PER_TURN {
                for cancelled in [true, false] {
                    let dir = tempfile::tempdir().unwrap();
                    let bin = recording_stub(dir.path(), "echo $$ > pid\nexec sleep 60");
                    let p = provider(bin, |s| {
                        (s.mode, s.transport, s.session) = (mode, transport, session);
                        if !cancelled {
                            s.turn_timeout = Duration::from_secs(2);
                        }
                    });
                    // Returns at once in every mode, so that the agent loop can
                    // drop the stream when the turn is cancelled.
                    let mut stream = start_turn(&p, &[user("hi")]).await;
                    if cancelled {
                        let pid = dir.path().join("pid");
                        tokio::select! {
                            _ = stream.next() => panic!("no event was due"),
                            _ = wait_for_file(&pid) => {}
                        }
                    } else {
                        let evs = drain(&mut stream).await;
                        assert!(
                            matches!(&evs[0], ProviderEvent::Error { message } if message.contains("timed out"))
                        );
                    }
                    drop(stream);
                    assert_ends(dir.path()).await;
                    assert!(p.resume.lock().await.is_none());
                }
            }
        }

        #[tokio::test]
        async fn a_large_prompt_passes_while_the_child_is_writing() {
            // More than one argument may hold (128 KB) and than a pipe holds.
            let text = "あ".repeat(200_000);
            for (mode, transport, session) in PER_TURN {
                let dir = tempfile::tempdir().unwrap();
                // Half a megabyte of output before the first byte is read.
                let bin = stub_bin(
                    dir.path(),
                    &format!(
                        r#"cd '{}'
i=0
while [ $i -lt 4000 ]; do
  printf '{{"type":"system","pad":"%0100d"}}\n' 0
  i=$((i+1))
done
head -n 1 > in1
{OK_RESULT}"#,
                        dir.path().display()
                    ),
                );
                let p = provider(bin, |s| {
                    (s.mode, s.transport, s.session) = (mode, transport, session);
                    s.turn_timeout = Duration::from_secs(60);
                });
                let evs = run_turn(&p, &[user(&text)]).await;
                assert!(
                    !evs.iter().any(|e| matches!(e, ProviderEvent::Error { .. })),
                    "{evs:?}"
                );
                assert!(prompt_in(dir.path(), "in1").ends_with(&text));
            }
        }

        #[tokio::test]
        async fn a_child_that_never_reads_can_still_answer() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(
                dir.path(),
                r#"exec 0<&-
echo '{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["bad option"]}'
exit 1"#,
            );
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            let evs = run_turn(&p, &[user(&"x".repeat(300_000))]).await;
            assert_eq!(evs.len(), 2);
            assert!(matches!(&evs[0], ProviderEvent::Error { message } if message == "bad option"));
        }

        #[tokio::test]
        async fn oneshot_resumes_the_session_and_sends_only_the_new_message() {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(dir.path(), OK_RESULT);
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            let mut history = vec![user("one")];
            run_turn(&p, &history).await;
            history.extend([assistant("ok"), user("two")]);
            run_turn(&p, &history).await;
            let id = flag_value(dir.path(), "args1", "--session-id").unwrap();
            assert_eq!(flag_value(dir.path(), "args2", "--resume"), Some(id));
            assert_eq!(prompt_in(dir.path(), "in2"), "two");
        }

        #[tokio::test]
        async fn another_system_prompt_starts_a_session_of_its_own() {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(dir.path(), OK_RESULT);
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            let system = |text: &str| Message::System {
                content: text.into(),
            };
            run_turn(&p, &[system("a"), user("one")]).await;
            run_turn(
                &p,
                &[system("b"), user("one"), assistant("ok"), user("two")],
            )
            .await;
            assert_eq!(flag_value(dir.path(), "args2", "--resume"), None);
            assert_eq!(
                prompt_in(dir.path(), "in2"),
                "User: one\n\nAssistant: ok\n\nUser: two"
            );
        }

        #[tokio::test]
        async fn a_failed_first_turn_leaves_no_session_to_resume() {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(
                dir.path(),
                &format!("[ $n = 1 ] && {{ echo 'no network' >&2; exit 1; }}\n{OK_RESULT}"),
            );
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            let evs = run_turn(&p, &[user("one")]).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message } if message.contains("no network"))
            );
            run_turn(&p, &[user("one"), user("two")]).await;
            assert_eq!(flag_value(dir.path(), "args2", "--resume"), None);
            assert_ne!(
                flag_value(dir.path(), "args1", "--session-id"),
                flag_value(dir.path(), "args2", "--session-id")
            );
            assert_eq!(prompt_in(dir.path(), "in2"), "one\n\ntwo");
        }

        #[tokio::test]
        async fn a_lost_session_is_replaced_by_one_with_the_whole_conversation() {
            // Reported in the result line, or on stderr only.
            for report in [
                r#"echo '{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["No conversation found with session ID: x"]}'"#,
                "echo 'No conversation found with session ID: x' >&2",
            ] {
                let dir = tempfile::tempdir().unwrap();
                let bin = recording_stub(
                    dir.path(),
                    &format!("[ $n = 2 ] && {{ {report}; exit 1; }}\n{OK_RESULT}"),
                );
                let p = provider(bin, |s| s.transport = Transport::OneShot);
                let mut history = vec![user("one")];
                run_turn(&p, &history).await;
                history.extend([assistant("ok"), user("two")]);
                let evs = run_turn(&p, &history).await;
                assert_eq!(evs.len(), 2);
                assert!(
                    matches!(&evs[0], ProviderEvent::Error { message } if message.contains("No conversation found"))
                );

                history.push(user("three"));
                let evs = run_turn(&p, &history).await;
                assert_eq!(super::tests::text_of(&evs), "ok");
                assert_eq!(flag_value(dir.path(), "args3", "--resume"), None);
                let id = flag_value(dir.path(), "args3", "--session-id").unwrap();
                assert_eq!(
                    prompt_in(dir.path(), "in3"),
                    "User: one\n\nAssistant: ok\n\nUser: two\n\nUser: three"
                );

                history.extend([assistant("ok"), user("four")]);
                run_turn(&p, &history).await;
                assert_eq!(flag_value(dir.path(), "args4", "--resume"), Some(id));
                assert_eq!(prompt_in(dir.path(), "in4"), "four");
            }
        }

        #[tokio::test]
        async fn another_failure_keeps_the_session() {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(
                dir.path(),
                &format!("[ $n = 2 ] && {{ echo 'overloaded' >&2; exit 1; }}\n{OK_RESULT}"),
            );
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            for _ in 0..3 {
                run_turn(&p, &[user("hi")]).await;
            }
            let id = flag_value(dir.path(), "args1", "--session-id");
            assert_eq!(flag_value(dir.path(), "args3", "--resume"), id);
        }

        #[tokio::test]
        async fn reset_starts_a_new_one_shot_session() {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(dir.path(), OK_RESULT);
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            run_turn(&p, &[user("one")]).await;
            p.reset_conversation().await;
            run_turn(&p, &[user("two")]).await;
            assert_eq!(flag_value(dir.path(), "args2", "--resume"), None);
            assert_ne!(
                flag_value(dir.path(), "args1", "--session-id"),
                flag_value(dir.path(), "args2", "--session-id")
            );
            assert_eq!(prompt_in(dir.path(), "in2"), "two");
        }

        #[tokio::test]
        async fn reset_replaces_the_resident_child() {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(
                dir.path(),
                &format!("echo $$ > pid\n{OK_RESULT}\nexec sleep 60"),
            );
            let p = provider(bin, |_| {});
            run_turn(&p, &[user("one"), assistant("ok"), user("two")]).await;
            assert_eq!(prompt_in(dir.path(), "in1"), "one\n\ntwo");
            p.reset_conversation().await;
            assert_ends(dir.path()).await;
            // Shorter than what the first child was sent: a count that had
            // survived would hide the message.
            run_turn(&p, &[user("three")]).await;
            assert_eq!(prompt_in(dir.path(), "in2"), "three");
        }

        #[tokio::test]
        async fn resident_child_serves_two_turns() {
            let dir = tempfile::tempdir().unwrap();
            // One turn's worth of events per line read from stdin, numbered by
            // a counter the process keeps. A fresh child per turn would reset
            // it to 1, so "turn2" proves the same process served both turns.
            let bin = stub_bin(
                dir.path(),
                r#"
n=0
while IFS= read -r line; do
  n=$((n+1))
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"turn%s"}}}\n' "$n"
  printf '{"type":"result","subtype":"success","is_error":false,"result":"done"}\n'
done
"#,
            );
            let p = provider(bin, |_| {});
            let mut history = vec![user("one")];
            let evs = run_turn(&p, &history).await;
            assert_eq!(super::tests::text_of(&evs), "turn1");

            history.push(Message::Assistant {
                content: "turn1".into(),
                tool_calls: vec![],
                reasoning_content: None,
            });
            history.push(user("two"));
            let evs = run_turn(&p, &history).await;
            assert_eq!(super::tests::text_of(&evs), "turn2");
        }

        #[tokio::test]
        async fn non_zero_exit_yields_one_error_then_done() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(
                dir.path(),
                "echo 'No conversation found with session ID: x' >&2\nexit 1",
            );
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            let evs = run_turn(&p, &[user("hi")]).await;
            assert_eq!(evs.len(), 2);
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message } if message.contains("No conversation found"))
            );
            assert!(matches!(evs[1], ProviderEvent::Done));
        }

        #[tokio::test]
        async fn unparsable_oneshot_output_is_reported() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(dir.path(), "echo 'not json'");
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            let evs = run_turn(&p, &[user("hi")]).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message } if message.contains("could not parse"))
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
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
            // The dead session was cleared, so the next turn starts a new child.
            assert!(p.session.lock().await.is_none());
        }

        #[tokio::test]
        async fn gateway_turn_streams() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(
                dir.path(),
                r#"printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hi"}}}\n'
printf '{"type":"result","subtype":"success","is_error":false,"result":"hi"}\n'"#,
            );
            let p = provider(bin, |s| s.mode = Mode::Gateway);
            let evs = run_turn(&p, &[user("hello")]).await;
            assert_eq!(super::tests::text_of(&evs), "hi");
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        }
    }
}
