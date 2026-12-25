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

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::ai::claude::{handle_frame, ClaudeParseState};
use crate::ai::cli_child;
use crate::ai::hosted::{
    known_at_start, transcript, Cancelled, Control, Fingerprint, Offer, PendingCall, Program,
    SeenCalls, CLAUDE_ALLOW_RULE, MCP_SERVER, REPEATED,
};
use crate::ai::{
    join_system, join_user_since, Capabilities, EventStream, HostedResult, Message, Provider,
    ProviderContext, ProviderEvent, ToolSpec,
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
/// What the resident child wrote since the last turn is read before the next
/// prompt is sent: until nothing has come for `SETTLE_QUIET`, and no longer
/// than `SETTLE_LIMIT`.
const SETTLE_QUIET: Duration = Duration::from_millis(50);
const SETTLE_LIMIT: Duration = Duration::from_millis(500);

/// Who owns the agent loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Claude Code runs its own tools and keeps its own session.
    Delegation,
    /// `--tools "" --strict-mcp-config`; no tools of Claude Code.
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
    /// agent-cli's own tools to offer; `None` is the default list, and occurs
    /// only with a person at the prompt.
    pub agent_tools: Option<Vec<String>>,
    pub permission_mode: Option<String>,
    pub turn_timeout: Duration,
    pub max_budget_usd: Option<f64>,
    pub system_prompt_mode: SystemPromptMode,
    pub extra_args: Vec<String>,
}

impl Settings {
    fn from_entry(entry: &ProviderEntry, bin: PathBuf) -> Result<Self> {
        let settings = Self {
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
            agent_tools: entry.agent_tools.clone(),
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
        };
        if settings.may_offer() && names_own_server(&settings.extra_args) {
            return Err(AppError::provider(
                "claude-cli",
                format!(
                    "[provider.claude-cli] extra_args: --mcp-config names a server \"{MCP_SERVER}\". \
                     That name belongs to the server through which agent-cli offers its own tools.\n  \
                     Give your server another name, or set agent_tools = [] to offer none."
                ),
            ));
        }
        Ok(settings)
    }

    /// Whether Claude Code itself gets no tools at all.
    fn no_tools(&self) -> bool {
        self.mode == Mode::Gateway || self.tools.as_ref().is_some_and(|t| t.concat().is_empty())
    }

    /// Whether agent-cli's tools may be offered: those `agent_tools` names, or
    /// the default ones where Claude Code has tools of its own.
    fn may_offer(&self) -> bool {
        match &self.agent_tools {
            Some(names) => !names.is_empty(),
            None => !self.no_tools(),
        }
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
    /// The `--mcp-config` value that offers agent-cli's own tools.
    pub agent_server: Option<String>,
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

    let own_rule = plan.agent_server.as_ref().map(|_| CLAUDE_ALLOW_RULE);
    match s.mode {
        // Gateway runs without tools of Claude Code; the configured tool
        // policy is deliberately ignored so the two cannot half-overlap.
        Mode::Gateway => {
            push_tools(&mut a, "", &s.extra_args);
            push_agent_server(&mut a, plan);
            push_allowed(&mut a, None, own_rule);
        }
        Mode::Delegation => {
            if let Some(tools) = &s.tools {
                push_tools(&mut a, &tools.join(","), &s.extra_args);
            }
            push_agent_server(&mut a, plan);
            push_allowed(&mut a, s.allowed_tools.as_deref(), own_rule);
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

/// Push the server for agent-cli's own tools. The flag takes several values and
/// adds up when repeated, so one in `extra_args` keeps working; what follows
/// here is always the next flag, `--allowed-tools`.
fn push_agent_server(a: &mut Vec<String>, plan: &TurnPlan) {
    if let Some(config) = &plan.agent_server {
        a.push("--mcp-config".into());
        a.push(config.clone());
    }
}

/// Push the user's allow rules and `own`, the one for agent-cli's server, as
/// one `--allowed-tools`. Without `own` the user's list is passed as it is.
fn push_allowed(a: &mut Vec<String>, user: Option<&[String]>, own: Option<&str>) {
    let rules = match (user, own) {
        (None, None) => return,
        (Some(user), None) => user.join(","),
        (user, Some(own)) => user
            .unwrap_or_default()
            .iter()
            .map(String::as_str)
            .filter(|rule| !rule.is_empty())
            .chain([own])
            .collect::<Vec<_>>()
            .join(","),
    };
    a.push("--allowed-tools".into());
    a.push(rules);
}

/// Whether a `--mcp-config` in `extra_args` names a server like agent-cli's own.
fn names_own_server(extra_args: &[String]) -> bool {
    mcp_config_values(extra_args).into_iter().any(|value| {
        let config = serde_json::from_str::<Value>(value).ok().or_else(|| {
            // Not JSON, so a file. One that cannot be read is left to Claude
            // Code to report; anything but a plain file might block here.
            let path = std::path::Path::new(value);
            let text = path
                .is_file()
                .then(|| std::fs::read_to_string(path).ok())
                .flatten()?;
            serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
        });
        config
            .as_ref()
            .and_then(|c| c.get("mcpServers"))
            .and_then(|servers| servers.get(MCP_SERVER))
            .is_some()
    })
}

/// The values of every `--mcp-config` in `args`, written `--mcp-config a b` or
/// `--mcp-config=a`.
fn mcp_config_values(args: &[String]) -> Vec<&str> {
    const FLAG: &str = "--mcp-config";
    let mut values = Vec::new();
    let mut args = args.iter().map(String::as_str).peekable();
    while let Some(arg) = args.next() {
        if arg == FLAG {
            values.extend(args.next());
            while let Some(more) = args.next_if(|a| a.len() < 2 || !a.starts_with('-')) {
                values.push(more);
            }
        } else if let Some(value) = arg.strip_prefix(FLAG).and_then(|a| a.strip_prefix('=')) {
            values.push(value);
        }
    }
    values
}

/// Keeps the texts of successive assistant messages of a turn apart.
#[derive(Default)]
struct Joiner {
    /// Line feeds at the end of the text so far, two at the most.
    trailing: usize,
    any: bool,
    /// Another message has begun since the last text.
    pending: bool,
}

impl Joiner {
    fn message_starts(&mut self) {
        self.pending = self.any;
    }

    /// `delta`, with what is missing of a blank line in front of it when it is
    /// the first text of a further message.
    fn join(&mut self, delta: String) -> String {
        if delta.is_empty() {
            return delta;
        }
        let only_feeds = delta.bytes().all(|b| b == b'\n');
        let leading = delta.bytes().take_while(|b| *b == b'\n').count();
        let mut text = delta;
        if self.pending && !only_feeds {
            let missing = 2usize.saturating_sub(self.trailing + leading);
            text.insert_str(0, &"\n".repeat(missing));
            self.pending = false;
        }
        self.trailing = if only_feeds {
            self.trailing + leading
        } else {
            text.bytes().rev().take_while(|b| *b == b'\n').count()
        }
        .min(2);
        self.any = true;
        text
    }
}

/// Parser state carried across the lines of one turn.
#[derive(Default)]
pub(crate) struct LineState {
    claude: ClaudeParseState,
    joiner: Joiner,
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
                if event.get("type").and_then(|t| t.as_str()) == Some("message_start") {
                    st.joiner.message_starts();
                }
                let outcome = handle_frame(&event.to_string(), &mut st.claude);
                for ev in outcome.events {
                    match ev {
                        ProviderEvent::Text { delta } => events.push(ProviderEvent::Text {
                            delta: st.joiner.join(delta),
                        }),
                        ProviderEvent::Thinking { .. } => events.push(ev),
                        _ => {}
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

/// The notice for an `init` line in which agent-cli's server is missing or not
/// connected; `None` for every other line.
fn server_notice(v: &Value) -> Option<String> {
    let field = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    if field(v, "type")? != "system" || field(v, "subtype")? != "init" {
        return None;
    }
    let servers = v.get("mcp_servers")?.as_array()?;
    let status = servers
        .iter()
        .find(|s| field(s, "name").as_deref() == Some(MCP_SERVER))
        .map(|s| field(s, "status").unwrap_or_else(|| "unknown".into()));
    let state = match status.as_deref() {
        Some("connected") => return None,
        Some(status) => format!("its state is \"{status}\""),
        None => "Claude Code has left it out".to_string(),
    };
    Some(format!(
        "[provider.claude-cli] agent_tools: Claude Code is not connected to agent-cli's own \
         server ({state}); the turn goes on without agent-cli's tools"
    ))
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

/// The only writer of a child's stdin, which prompts and answers share. It is a
/// task of its own, so that nobody who reads the child's output ever waits for
/// the child to read, and a line is never cut off by the end of a turn.
struct Input {
    lines: Option<mpsc::UnboundedSender<String>>,
    task: JoinHandle<std::io::Result<()>>,
}

impl Input {
    fn new(mut stdin: ChildStdin) -> Self {
        let (lines, mut queue) = mpsc::unbounded_channel::<String>();
        let task = tokio::spawn(async move {
            while let Some(mut line) = queue.recv().await {
                line.push('\n');
                stdin.write_all(line.as_bytes()).await?;
                stdin.flush().await?;
            }
            Ok(())
        });
        Self {
            lines: Some(lines),
            task,
        }
    }

    /// Queue one line. A child that no longer reads is noticed by its output.
    fn send(&self, line: String) {
        if let Some(lines) = &self.lines {
            let _ = lines.send(line);
        }
    }

    /// End the child's stdin after the lines queued so far.
    fn close(&mut self) {
        self.lines = None;
    }

    /// Why writing failed, if it did. For a child that has ended.
    async fn error(&mut self) -> Option<std::io::Error> {
        self.close();
        match tokio::time::timeout(STDERR_GRACE, &mut self.task).await {
            Ok(Ok(Err(e))) => Some(e),
            _ => None,
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The child's piped ends, plus a background drain of stderr.
struct ChildParts {
    child: Child,
    input: Input,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr_tail: Arc<StdMutex<VecDeque<String>>>,
    stderr_task: Option<JoinHandle<()>>,
    seen: SeenCalls,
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
        input: Input::new(stdin),
        stdout: BufReader::new(stdout).lines(),
        stderr_tail,
        stderr_task,
        seen: SeenCalls::default(),
    })
}

impl ChildParts {
    /// Close the child's stdin, wait for it to end by itself, and kill it after
    /// [`EXIT_GRACE`]. Its remaining output is read and dropped, because a full
    /// pipe would keep it from ending.
    async fn finish(&mut self) -> Option<ExitStatus> {
        self.input.close();
        let (child, stdout) = (&mut self.child, &mut self.stdout);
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
            let _ = self.child.start_kill();
        }
        ended.ok().flatten()
    }

    /// Everything known about why the child's output ended without a result.
    async fn ending(&mut self, stray: Option<&str>) -> String {
        let status = self.finish().await;
        if let Some(task) = self.stderr_task.take() {
            let _ = tokio::time::timeout(STDERR_GRACE, task).await;
        }
        let mut detail = format!(
            "exit {} {}",
            status
                .map(|s| s.to_string())
                .unwrap_or_else(|| "unknown".into()),
            tail_text(&self.stderr_tail)
        );
        if let Some(stray) = stray {
            detail.push_str(&format!("\n  could not parse: {stray}"));
        }
        if let Some(e) = self.input.error().await {
            detail.push_str(&format!("\n  sending the prompt failed: {e}"));
        }
        detail
    }

    /// Read what the resident child wrote while no turn ran. Requests are
    /// answered; the rest belongs to no turn and must not reach the next one,
    /// least of all a `result` line, which would end it.
    ///
    /// A gap remains. A call says neither which turn nor which prompt it belongs
    /// to, so one that work of an earlier turn (a background task, say) makes
    /// after this look is taken for a call of the new turn and runs in it, under
    /// the same rules and questions as any other. Nothing Claude Code documents
    /// tells the two apart: its lines do not say when it has taken up the
    /// prompt, and even then such work would go on beside the new turn.
    async fn settle(&mut self, offer: &Offer) {
        let limit = Instant::now() + SETTLE_LIMIT;
        while Instant::now() < limit {
            let next = tokio::time::timeout(SETTLE_QUIET, self.stdout.next_line()).await;
            let Ok(Ok(Some(line))) = next else { return };
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            match offer.claude_line(&v) {
                Some(
                    Control::Answer(answer)
                    | Control::Cancel {
                        answer: Some(answer),
                        ..
                    },
                ) => self.input.send(answer),
                Some(Control::Call(call)) => self
                    .input
                    .send(call.answer("not run: no turn of agent-cli was running", true)),
                Some(Control::Cancel { .. } | Control::Unanswerable) => {}
                None if v.get("type").and_then(Value::as_str) == Some("result") => {
                    tracing::warn!(target: "agent_cli::ai::claude_code", "Claude Code ended a turn of its own between two turns; what it said there is not shown");
                }
                None => {}
            }
        }
    }
}

fn tail_text(tail: &Arc<StdMutex<VecDeque<String>>>) -> String {
    tail.lock()
        .map(|t| t.iter().cloned().collect::<Vec<_>>().join("\n"))
        .unwrap_or_default()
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

/// The time limit of a turn. It stands still while a hosted call is open: the
/// user may take any time to answer, and the tool has limits of its own.
struct Clock {
    deadline: Instant,
    stopped: Option<Instant>,
}

impl Clock {
    fn start(limit: Duration) -> Self {
        Self {
            deadline: Instant::now() + limit,
            stopped: None,
        }
    }

    fn stop(&mut self) {
        self.stopped.get_or_insert_with(Instant::now);
    }

    fn go_on(&mut self) {
        if let Some(since) = self.stopped.take() {
            self.deadline += since.elapsed();
        }
    }

    async fn expired(&self) {
        match self.stopped {
            None => tokio::time::sleep_until(self.deadline).await,
            Some(_) => std::future::pending().await,
        }
    }
}

/// A call Claude Code waits for, and where its result will arrive.
struct OpenCall {
    call: PendingCall,
    reply: oneshot::Receiver<HostedResult>,
}

/// The first of the open calls that is settled; `Err` when it was not run.
async fn next_reply(
    open: &mut [OpenCall],
) -> (
    usize,
    std::result::Result<HostedResult, oneshot::error::RecvError>,
) {
    std::future::poll_fn(|cx| {
        for (i, call) in open.iter_mut().enumerate() {
            if let Poll::Ready(result) = Pin::new(&mut call.reply).poll(cx) {
                return Poll::Ready((i, result));
            }
        }
        Poll::Pending
    })
    .await
}

/// What happens next in a turn.
enum Next {
    Event(ProviderEvent),
    /// The `result` line, with its events up to `Done`.
    Finished(Vec<ProviderEvent>),
    TimedOut,
    ReadFailed(std::io::Error),
    /// The output ended without a result.
    Ended,
}

/// The reading side of one turn: ordinary lines become events, requests are
/// answered, calls are passed on and their results sent back.
struct Exchange<'a> {
    offer: Offer,
    notices: &'a Notices,
    partial: bool,
    lines: LineState,
    clock: Clock,
    open: Vec<OpenCall>,
    ready: VecDeque<ProviderEvent>,
}

impl<'a> Exchange<'a> {
    fn new(offer: Offer, notices: &'a Notices, settings: &Settings) -> Self {
        Self {
            offer,
            notices,
            partial: settings.partial_messages(),
            lines: LineState::default(),
            clock: Clock::start(settings.turn_timeout),
            open: Vec::new(),
            ready: VecDeque::new(),
        }
    }

    async fn next(&mut self, parts: &mut ChildParts) -> Next {
        loop {
            if let Some(ev) = self.ready.pop_front() {
                return Next::Event(ev);
            }
            let line = tokio::select! {
                biased;
                (i, result) = next_reply(&mut self.open), if !self.open.is_empty() => {
                    let call = self.open.remove(i).call;
                    self.tick();
                    parts.input.send(match result {
                        Ok(r) => call.answer(&r.content, r.is_error),
                        Err(_) => call.answer("not run", true),
                    });
                    continue;
                }
                line = parts.stdout.next_line() => line,
                _ = self.clock.expired() => return Next::TimedOut,
            };
            let line = match line {
                Ok(Some(line)) => line,
                Ok(None) => return Next::Ended,
                Err(e) => return Next::ReadFailed(e),
            };
            if let Some(finished) = self.take_line(&line, &parts.input, &mut parts.seen) {
                return Next::Finished(finished);
            }
        }
    }

    /// Handle one line; `Some` holds the events of the `result` line.
    fn take_line(
        &mut self,
        line: &str,
        input: &Input,
        seen: &mut SeenCalls,
    ) -> Option<Vec<ProviderEvent>> {
        let parsed = serde_json::from_str::<Value>(line.trim()).ok();
        match parsed.as_ref().and_then(|v| self.offer.claude_line(v)) {
            Some(control) => {
                self.control(control, input, seen);
                return None;
            }
            None if !self.offer.is_empty() => {
                if let Some(notice) = parsed.as_ref().and_then(server_notice) {
                    self.notices.tell(notice);
                }
            }
            None => {}
        }
        let outcome = match &parsed {
            Some(v) => map_value(v, &mut self.lines, self.partial),
            // An empty line, or one that is not JSON.
            None => map_line(line, &mut self.lines, self.partial),
        };
        if outcome.turn_done {
            return Some(outcome.events);
        }
        self.ready.extend(outcome.events);
        None
    }

    fn control(&mut self, control: Control, input: &Input, seen: &mut SeenCalls) {
        match control {
            Control::Answer(answer) => input.send(answer),
            Control::Call(call) => {
                if !seen.first_request(call.request_id()) {
                    // While the first one is open, its answer serves both.
                    let id = Cancelled::Request(call.request_id().clone());
                    if !self.open.iter().any(|open| open.call.is(&id)) {
                        input.send(call.answer(REPEATED, true));
                    }
                    return;
                }
                if !seen.first_message(&call) {
                    input.send(call.answer(REPEATED, true));
                    return;
                }
                let (reply, receiver) = oneshot::channel();
                self.ready.push_back(ProviderEvent::HostedCall {
                    name: call.tool.name.clone(),
                    args: call.tool.args.clone(),
                    reply,
                });
                self.open.push(OpenCall {
                    call,
                    reply: receiver,
                });
                self.tick();
            }
            Control::Cancel { call, answer } => {
                self.withdraw(&call);
                if let Some(answer) = answer {
                    input.send(answer);
                }
            }
            Control::Unanswerable => {
                tracing::debug!(target: "agent_cli::ai::claude_code", "control request without an id ignored");
            }
        }
    }

    /// Dropping the receiver closes the question or abandons the tool.
    fn withdraw(&mut self, cancelled: &Cancelled) {
        self.open.retain(|open| !open.call.is(cancelled));
        self.tick();
    }

    /// Stop the clock while a call is open.
    fn tick(&mut self) {
        if self.open.is_empty() {
            self.clock.go_on();
        } else {
            self.clock.stop();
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
            agent_tools: None,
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
            agent_server: None,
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

    fn offered_plan() -> TurnPlan {
        TurnPlan {
            agent_server: Some("CONFIG".into()),
            ..plan()
        }
    }

    #[test]
    fn the_offer_adds_the_server_and_one_allow_rule() {
        let rule = "mcp__agent-cli__*";
        // Behind the seven JSON flags.
        let tail = |s: &Settings| build_args(s, &offered_plan()).split_off(7);
        let mut s = settings();
        assert_eq!(
            tail(&s),
            ["--mcp-config", "CONFIG", "--allowed-tools", rule]
        );
        s.tools = Some(Vec::new());
        s.allowed_tools = Some(vec!["Read".into(), "Bash(git *)".into()]);
        s.permission_mode = Some("default".into());
        s.extra_args = vec!["--mcp-config".into(), "my.json".into()];
        assert_eq!(
            tail(&s),
            [
                "--tools",
                "",
                "--strict-mcp-config",
                "--mcp-config",
                "CONFIG",
                "--allowed-tools",
                "Read,Bash(git *),mcp__agent-cli__*",
                "--permission-mode",
                "default",
                "--mcp-config",
                "my.json",
            ]
        );
        // Gateway ignores the user's tool policy, and only that.
        s.mode = Mode::Gateway;
        assert_eq!(
            tail(&s),
            [
                "--tools",
                "",
                "--strict-mcp-config",
                "--mcp-config",
                "CONFIG",
                "--allowed-tools",
                rule,
                "--no-session-persistence",
                "--mcp-config",
                "my.json",
            ]
        );
        s.mode = Mode::Delegation;
        s.allowed_tools = Some(Vec::new());
        let args = tail(&s);
        assert!(args.windows(2).any(|w| w == ["--allowed-tools", rule]));
        // Without an offer the list goes out as it was written.
        assert!(build_args(&s, &plan())
            .windows(2)
            .any(|w| w == ["--allowed-tools", ""]));
    }

    #[test]
    fn the_default_tools_are_offered_only_next_to_tools_of_claude_code() {
        let may = |mode, tools: Option<Vec<&str>>, agent: Option<Vec<&str>>| {
            let own = |l: Vec<&str>| l.into_iter().map(String::from).collect();
            let mut s = settings();
            (s.mode, s.tools, s.agent_tools) = (mode, tools.map(own), agent.map(own));
            s.may_offer()
        };
        assert!(may(Mode::Delegation, None, None));
        assert!(may(Mode::Delegation, Some(vec!["Read"]), None));
        assert!(!may(Mode::Delegation, Some(vec![]), None));
        assert!(!may(Mode::Delegation, Some(vec![""]), None));
        assert!(!may(Mode::Gateway, None, None));
        assert!(!may(Mode::Delegation, None, Some(vec![])));
        assert!(may(Mode::Gateway, None, Some(vec!["all"])));
        assert!(may(Mode::Delegation, Some(vec![]), Some(vec!["read"])));
    }

    #[test]
    fn a_server_of_the_user_may_not_have_our_name() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_string()
        };
        let ours = r#"{"mcpServers":{"x":{},"agent-cli":{"command":"x"}}}"#;
        let theirs = r#"{"mcpServers":{"agent-cli2":{"command":"agent-cli"}}}"#;
        let (bad, good) = (file("bad.json", ours), file("good.json", theirs));
        let broken = file("broken.json", "{");
        let read = |extra: &[&str], agent_tools: Option<Vec<String>>, mode: Option<&str>| {
            let entry = ProviderEntry {
                extra_args: Some(extra.iter().map(|a| a.to_string()).collect()),
                agent_tools,
                mode: mode.map(String::from),
                ..Default::default()
            };
            Settings::from_entry(&entry, PathBuf::from("claude")).map_err(|e| e.to_string())
        };
        let equals = format!("--mcp-config={bad}");
        for extra in [
            vec!["--mcp-config", ours],
            vec!["--mcp-config", &bad],
            vec!["--mcp-config", &good, theirs, &bad, "--debug"],
            vec!["--mcp-config", &good, "--mcp-config", &bad],
            vec![equals.as_str()],
        ] {
            let message = read(&extra, None, None).unwrap_err();
            assert!(message.contains("extra_args"), "{message}");
            assert!(message.contains("agent_tools = []"), "{message}");
            // Nothing is offered here, so nothing is in the way.
            assert!(read(&extra, Some(vec![]), None).is_ok());
            assert!(read(&extra, None, Some("gateway")).is_ok());
        }
        for extra in [
            vec!["--mcp-config", good.as_str(), theirs],
            vec!["--mcp-config", broken.as_str(), "/no/such/file.json"],
            vec!["--mcp-config", good.as_str(), "--append", bad.as_str()],
            vec!["--mcp-config"],
        ] {
            assert!(read(&extra, None, None).is_ok(), "{extra:?}");
        }
    }

    #[test]
    fn messages_of_one_turn_are_kept_apart() {
        // `|` stands for the start of a message.
        let joined = |deltas: &[&str]| {
            let start = r#"{"type":"stream_event","event":{"type":"message_start"}}"#.to_string();
            let lines: Vec<String> = deltas
                .iter()
                .map(|d| match *d {
                    "|" => start.clone(),
                    text => json!({"type": "stream_event", "event": {
                        "type": "content_block_delta",
                        "delta": {"type": "text_delta", "text": text}}})
                    .to_string(),
                })
                .collect();
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            text_of(&events(&lines, true).0)
        };
        assert_eq!(joined(&["|", "a", "|", "b", "c"]), "a\n\nbc");
        assert_eq!(joined(&["|", "a\n", "|", "b"]), "a\n\nb");
        assert_eq!(joined(&["|", "a\n", "|", "\n", "b"]), "a\n\nb");
        assert_eq!(joined(&["|", "a", "\n\n", "|", "b"]), "a\n\nb");
        assert_eq!(joined(&["|", "a", "|", "\n\n\nb"]), "a\n\n\nb");
        // A message without text in between makes no difference.
        assert_eq!(joined(&["|", "a", "|", "|", "b"]), "a\n\nb");
        assert_eq!(joined(&["|", "|", "\n", "a", "b\n"]), "\nab\n");
    }

    #[test]
    fn an_init_line_without_our_server_gives_a_notice() {
        let notice = |servers: Value| {
            server_notice(&json!({"type": "system", "subtype": "init", "mcp_servers": servers}))
        };
        assert_eq!(
            notice(json!([{"name": "agent-cli", "status": "connected"}])),
            None
        );
        let failed = notice(json!([{"name": "agent-cli", "status": "failed"}])).unwrap();
        assert!(failed.contains("agent_tools") && failed.contains("\"failed\""));
        assert!(notice(json!([{"name": "x", "status": "connected"}])).is_some());
        assert_eq!(
            server_notice(&json!({"type": "system", "subtype": "init"})),
            None
        );
        assert_eq!(server_notice(&json!({"type": "result"})), None);
    }

    #[test]
    fn a_transcript_names_the_calls() {
        let messages = [
            Message::User {
                content: "who?".into(),
            },
            Message::Assistant {
                content: "Looking.".into(),
                tool_calls: vec![crate::ai::ToolCall {
                    id: "1".into(),
                    name: "list_agents".into(),
                    arguments: json!({"a": 1}),
                }],
                reasoning_content: None,
            },
            Message::ToolResult {
                tool_use_id: "1".into(),
                content: "bob".into(),
                is_error: false,
            },
        ];
        assert_eq!(
            whole_conversation(&messages),
            "User: who?\n\nAssistant: Looking.\n(tool call: list_agents {\"a\":1})\n\nTool result: bob"
        );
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
            start_offering(p, messages, &[]).await
        }

        async fn start_offering<'a>(
            p: &'a ClaudeCodeProvider,
            messages: &[Message],
            tools: &[ToolSpec],
        ) -> EventStream<'a> {
            for _ in 0..50 {
                match p.complete_stream(messages, tools).await {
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
                notices: Notices::default(),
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
            assert_eq!(
                prompt_in(dir.path(), "in1"),
                "User: one\n\nAssistant: ok\n\nUser: two"
            );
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

        // --- agent-cli's own tools -------------------------------------------

        const RESIDENT: (Mode, Transport, SessionMode) =
            (Mode::Delegation, Transport::Stream, SessionMode::Persistent);

        fn every_mode() -> impl Iterator<Item = (Mode, Transport, SessionMode)> {
            PER_TURN.into_iter().chain([RESIDENT])
        }

        fn tool(name: &str) -> ToolSpec {
            ToolSpec {
                name: name.into(),
                description: format!("Does {name}."),
                schema: json!({"type": "object"}),
            }
        }

        /// A provider that offers `send_to` and `list_agents` in any mode.
        fn offering(
            bin: PathBuf,
            (mode, transport, session): (Mode, Transport, SessionMode),
        ) -> ClaudeCodeProvider {
            provider(bin, |s| {
                (s.mode, s.transport, s.session) = (mode, transport, session);
                s.agent_tools = Some(vec!["send_to".into(), "list_agents".into()]);
                s.turn_timeout = Duration::from_secs(30);
            })
        }

        fn both() -> Vec<ToolSpec> {
            vec![tool("send_to"), tool("list_agents")]
        }

        /// The MCP message as Claude Code sends it.
        fn request(id: &str, message: Value) -> String {
            json!({"type": "control_request", "request_id": id, "request": {
                "subtype": "mcp_message", "server_name": "agent-cli", "message": message}})
            .to_string()
        }

        fn call_line(id: &str, tool: &str) -> String {
            request(
                id,
                json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": {"name": tool, "arguments": {"to": id}}}),
            )
        }

        /// Shell: write `line`, which holds no single quote.
        fn say(line: &str) -> String {
            format!("printf '%s\\n' '{line}'\n")
        }

        /// Shell: file the next line on stdin at the end of `got`.
        const TAKE: &str = "IFS= read -r line; printf '%s\\n' \"$line\" >> got\n";

        /// Shell: go on with further turns, if there are any, until the end of
        /// the input.
        const MORE_TURNS: &str = r#"while IFS= read -r line; do
  printf '%s\n' "$line" >> later
  echo '{"type":"result","subtype":"success","is_error":false,"result":"ok"}'
done"#;

        fn got(dir: &std::path::Path) -> Vec<Value> {
            recorded(dir, "got")
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }

        /// What the model is told in the answer to a call: text and error flag.
        fn told(answer: &Value) -> (String, bool) {
            let result = &answer["response"]["response"]["mcp_response"]["result"];
            (
                result["content"][0]["text"].as_str().unwrap().to_string(),
                result["isError"].as_bool().unwrap(),
            )
        }

        type Reply = oneshot::Sender<HostedResult>;

        async fn next_call(stream: &mut EventStream<'_>) -> (String, Value, Reply) {
            match stream.next().await {
                Some(ProviderEvent::HostedCall { name, args, reply }) => (name, args, reply),
                other => panic!("expected a call, got {other:?}"),
            }
        }

        fn answer(reply: Reply, content: &str, is_error: bool) {
            reply
                .send(HostedResult {
                    content: content.into(),
                    is_error,
                })
                .unwrap();
        }

        fn no_error(evs: &[ProviderEvent]) {
            assert!(
                !evs.iter().any(|e| matches!(e, ProviderEvent::Error { .. })),
                "{evs:?}"
            );
        }

        fn runs(dir: &std::path::Path) -> usize {
            recorded(dir, "runs").lines().count()
        }

        #[tokio::test]
        async fn every_mode_offers_the_tools_and_answers_a_call() {
            for mode in every_mode() {
                let dir = tempfile::tempdir().unwrap();
                let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
                let bin = recording_stub(
                    dir.path(),
                    &[
                        &say(&request("R1", list)),
                        TAKE,
                        &say(&call_line("R2", "send_to")),
                        &say(&call_line("R3", "list_agents")),
                        TAKE,
                        TAKE,
                        OK_RESULT,
                        "\n",
                        MORE_TURNS,
                    ]
                    .concat(),
                );
                let p = offering(bin, mode);
                let mut stream = start_offering(&p, &[user("hi")], &both()).await;
                let (name, args, first) = next_call(&mut stream).await;
                assert_eq!((name.as_str(), &args), ("send_to", &json!({"to": "R2"})));
                let (name, _, second) = next_call(&mut stream).await;
                assert_eq!(name, "list_agents");
                // Answered in another order than asked.
                answer(second, "none", false);
                answer(first, "user denied", true);
                let evs = drain(&mut stream).await;
                drop(stream);
                no_error(&evs);
                assert!(matches!(evs.last(), Some(ProviderEvent::Done)));

                let got = got(dir.path());
                let tools = &got[0]["response"]["response"]["mcp_response"]["result"]["tools"];
                assert_eq!(tools.as_array().unwrap().len(), 2);
                let of = |id: &str| {
                    let mut hits = got.iter().filter(|a| a["response"]["request_id"] == id);
                    let hit = told(hits.next().unwrap());
                    assert!(hits.next().is_none());
                    hit
                };
                assert_eq!(of("R2"), ("user denied".to_string(), true));
                assert_eq!(of("R3"), ("none".to_string(), false));
                let rule = flag_value(dir.path(), "args1", "--allowed-tools");
                assert_eq!(rule.as_deref(), Some("mcp__agent-cli__*"));
                let config = flag_value(dir.path(), "args1", "--mcp-config").unwrap();
                assert!(config.contains(r#""type":"sdk""#), "{config}");
            }
        }

        /// Neither a request with the id of an earlier one nor a new request
        /// around the same message runs the tool again, also in a later turn of
        /// the same child.
        #[tokio::test]
        async fn a_repeated_call_runs_once() {
            let dir = tempfile::tempdir().unwrap();
            let call = say(&call_line("R2", "send_to"));
            let mut again: Value = serde_json::from_str(&call_line("R2", "send_to")).unwrap();
            again["request_id"] = json!("R9");
            let again = say(&again.to_string());
            let ok = format!("{OK_RESULT}\n");
            let script = [
                &call, &call, &again, TAKE, TAKE, &call, TAKE, &ok, TAKE, &call, TAKE, &ok,
                MORE_TURNS,
            ];
            let bin = recording_stub(dir.path(), &script.concat());
            let p = offering(
                bin,
                (Mode::Delegation, Transport::Stream, SessionMode::Persistent),
            );
            let mut stream = start_offering(&p, &[user("hi")], &both()).await;
            let (_, _, reply) = next_call(&mut stream).await;
            // Time for the repeated ones, which come at once.
            let early = tokio::time::timeout(Duration::from_millis(300), stream.next()).await;
            assert!(early.is_err(), "{early:?}");
            answer(reply, "one", false);
            let evs = drain(&mut stream).await;
            no_error(&evs);
            assert!(!evs
                .iter()
                .any(|e| matches!(e, ProviderEvent::HostedCall { .. })));
            drop(stream);
            let mut stream = start_offering(&p, &[user("hi"), user("b")], &both()).await;
            let evs = drain(&mut stream).await;
            no_error(&evs);
            assert!(!evs
                .iter()
                .any(|e| matches!(e, ProviderEvent::HostedCall { .. })));
            assert_eq!(runs(dir.path()), 1);

            let answers: Vec<_> = got(dir.path())
                .iter()
                .filter(|v| v["type"] == "control_response")
                .map(|v| {
                    (
                        v["response"]["request_id"].as_str().unwrap().to_string(),
                        told(v),
                    )
                })
                .collect();
            let refused = (REPEATED.to_string(), true);
            assert_eq!(
                answers,
                [
                    ("R9".to_string(), refused.clone()),
                    ("R2".to_string(), ("one".to_string(), false)),
                    ("R2".to_string(), refused.clone()),
                    ("R2".to_string(), refused),
                ]
            );
        }

        /// Where nothing is offered unasked, the start is that without the
        /// feature: also a server of the user's may then be called agent-cli.
        #[test]
        fn the_default_tools_need_a_person_at_the_prompt() {
            let dir = tempfile::tempdir().unwrap();
            let bin = stub_bin(dir.path(), "");
            let build = |at_prompt, more: &str| {
                let mut cfg: Config = toml::from_str(&format!(
                    "[provider]\nkind = \"claude-cli\"\n[provider.claude-cli]\nbin = {bin:?}\n{more}"
                ))
                .unwrap();
                cfg.start.at_prompt = at_prompt;
                ClaudeCodeProvider::from_config(&cfg, &ConfigSource::default())
            };
            let count = |at_prompt, more: &str| {
                let p = build(at_prompt, more).unwrap();
                p.offer(&both()).names().count()
            };
            assert_eq!(count(true, ""), 2);
            assert_eq!(count(false, ""), 0);
            assert_eq!(count(false, "agent_tools = [\"send_to\"]"), 1);
            let gateway = "mode = \"gateway\"";
            for at_prompt in [true, false] {
                assert!(!build(at_prompt, gateway).unwrap().capabilities().tool_use);
            }

            let own =
                r#"extra_args = ["--mcp-config", '{"mcpServers":{"agent-cli":{"command":"x"}}}']"#;
            let written = format!("{own}\nagent_tools = [\"send_to\"]");
            assert!(build(true, own).is_err());
            assert!(build(false, own).is_ok());
            assert!(build(false, &written).is_err());
            assert!(build(true, &format!("{own}\n{gateway}")).is_ok());
        }

        #[tokio::test]
        async fn without_an_offer_nothing_is_added() {
            for (mode, transport, session) in every_mode() {
                for (agent_tools, specs) in [(Some(vec![]), both()), (Some(vec!["all"]), vec![])] {
                    let dir = tempfile::tempdir().unwrap();
                    let p = provider(recording_stub(dir.path(), OK_RESULT), |s| {
                        (s.mode, s.transport, s.session) = (mode, transport, session);
                        s.agent_tools = agent_tools
                            .map(|l: Vec<&str>| l.into_iter().map(String::from).collect());
                    });
                    let mut stream = start_offering(&p, &[user("hi")], &specs).await;
                    no_error(&drain(&mut stream).await);
                    let args = recorded(dir.path(), "args1");
                    assert!(!args.contains("mcp-config\n{"), "{args}");
                    assert!(!args.contains("--allowed-tools"), "{args}");
                }
            }
        }

        #[tokio::test]
        async fn a_foreign_request_gets_an_error_answer_also_without_an_offer() {
            let ask = r#"{"type":"control_request","request_id":"P","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{}}}"#;
            for mode in every_mode() {
                for tools in [vec![], both()] {
                    let dir = tempfile::tempdir().unwrap();
                    let bin = recording_stub(dir.path(), &[&say(ask), TAKE, OK_RESULT].concat());
                    let p = offering(bin, mode);
                    let mut stream = start_offering(&p, &[user("hi")], &tools).await;
                    no_error(&drain(&mut stream).await);
                    let got = got(dir.path());
                    assert_eq!(got[0]["response"]["subtype"], "error");
                    assert_eq!(got[0]["response"]["request_id"], "P");
                }
            }
        }

        #[tokio::test]
        async fn a_call_nobody_runs_is_answered_as_not_run() {
            for mode in every_mode() {
                let dir = tempfile::tempdir().unwrap();
                let bin = recording_stub(
                    dir.path(),
                    &[&say(&call_line("R", "send_to")), TAKE, OK_RESULT].concat(),
                );
                let p = offering(bin, mode);
                let mut stream = start_offering(&p, &[user("hi")], &both()).await;
                drop(next_call(&mut stream).await);
                no_error(&drain(&mut stream).await);
                assert_eq!(told(&got(dir.path())[0]), ("not run".to_string(), true));
            }
        }

        #[tokio::test]
        async fn output_goes_on_and_the_clock_stands_still_while_a_call_is_open() {
            for mode in [PER_TURN[2], PER_TURN[4], RESIDENT] {
                let text = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"meanwhile"}}}"#;
                let dir = tempfile::tempdir().unwrap();
                let bin = recording_stub(
                    dir.path(),
                    &[
                        &say(&call_line("R", "send_to")),
                        &say(text),
                        TAKE,
                        "[ $n = 1 ] && exec sleep 60\n",
                    ]
                    .concat(),
                );
                let mut p = offering(bin, mode);
                p.settings.turn_timeout = Duration::from_secs(2);
                let mut stream = start_offering(&p, &[user("hi")], &both()).await;
                let (_, _, reply) = next_call(&mut stream).await;
                assert!(matches!(
                    stream.next().await,
                    Some(ProviderEvent::Text { delta }) if delta == "meanwhile"
                ));
                let waited = tokio::time::timeout(Duration::from_secs(3), stream.next()).await;
                assert!(waited.is_err(), "{waited:?}");
                answer(reply, "ok", false);
                // It runs again afterwards.
                let evs = drain(&mut stream).await;
                assert!(
                    matches!(&evs[0], ProviderEvent::Error { message } if message.contains("timed out")),
                    "{evs:?}"
                );
                assert_eq!(told(&got(dir.path())[0]).0, "ok");
            }
        }

        #[tokio::test]
        async fn a_cancelled_call_is_withdrawn() {
            let by_request = r#"{"type":"control_cancel_request","request_id":"R"}"#.to_string();
            let by_message = request(
                "N",
                json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                    "params": {"requestId": "R"}}),
            );
            for mode in every_mode() {
                for (cancel, answers) in [(&by_request, 0), (&by_message, 1)] {
                    let dir = tempfile::tempdir().unwrap();
                    let bin = recording_stub(
                        dir.path(),
                        &[
                            ": > got\n",
                            &say(&call_line("R", "send_to")),
                            &say(cancel),
                            &TAKE.repeat(answers),
                            "while [ ! -e go ]; do sleep 0.02; done\n",
                            OK_RESULT,
                        ]
                        .concat(),
                    );
                    let p = offering(bin, mode);
                    let mut stream = start_offering(&p, &[user("hi")], &both()).await;
                    let (_, _, mut reply) = next_call(&mut stream).await;
                    tokio::select! {
                        ev = stream.next() => panic!("no event was due: {ev:?}"),
                        _ = reply.closed() => {}
                    }
                    std::fs::write(dir.path().join("go"), "").unwrap();
                    no_error(&drain(&mut stream).await);
                    let got = got(dir.path());
                    assert_eq!(got.len(), answers);
                    assert!(got.iter().all(|a| a["response"]["request_id"] == "N"));
                }
            }
        }

        #[tokio::test]
        async fn a_result_gives_up_the_open_calls() {
            for mode in every_mode() {
                let dir = tempfile::tempdir().unwrap();
                let bin = recording_stub(
                    dir.path(),
                    &[&say(&call_line("R", "send_to")), OK_RESULT, "\ncat > rest"].concat(),
                );
                let p = offering(bin, mode);
                let mut stream = start_offering(&p, &[user("hi")], &both()).await;
                let (_, _, reply) = next_call(&mut stream).await;
                no_error(&drain(&mut stream).await);
                assert!(reply.is_closed());
                drop(stream);
                let rest = dir.path().join("rest");
                if mode == RESIDENT {
                    // The child lives on, so it is told.
                    wait_for_file(&rest).await;
                    let line = recorded(dir.path(), "rest");
                    assert!(told(&serde_json::from_str(&line).unwrap()).1);
                } else {
                    // Its input was closed, and it ended by itself.
                    assert_eq!(recorded(dir.path(), "rest"), "");
                }
            }
        }

        #[tokio::test]
        async fn a_child_that_ends_during_a_call_fails_the_turn() {
            for mode in every_mode() {
                let dir = tempfile::tempdir().unwrap();
                let bin = recording_stub(
                    dir.path(),
                    &[&say(&call_line("R", "send_to")), "echo gone >&2\nexit 3"].concat(),
                );
                let p = offering(bin, mode);
                let mut stream = start_offering(&p, &[user("hi")], &both()).await;
                let (_, _, reply) = next_call(&mut stream).await;
                let evs = drain(&mut stream).await;
                assert!(
                    matches!(&evs[0], ProviderEvent::Error { message } if message.contains("gone")),
                    "{evs:?}"
                );
                assert_eq!(evs.len(), 2);
                assert!(reply.is_closed());
            }
        }

        #[tokio::test]
        async fn large_prompts_and_results_pass_while_the_child_is_writing() {
            let text = "あ".repeat(200_000);
            let noise = r#"i=0
while [ $i -lt 4000 ]; do
  printf '{"type":"system","pad":"%0100d"}\n' 0
  i=$((i+1))
done
"#;
            for mode in every_mode() {
                let dir = tempfile::tempdir().unwrap();
                let body = [
                    &format!("cd '{}'\n", dir.path().display()),
                    noise,
                    "head -n 1 > in1\n",
                    &say(&call_line("A", "send_to")),
                    &say(&call_line("B", "send_to")),
                    noise,
                    "head -n 2 > got\n",
                    OK_RESULT,
                ]
                .concat();
                // `head` may take more than its lines from a pipe, but reads a
                // block at a time; nothing follows the lines it is given here.
                let p = offering(stub_bin(dir.path(), &body), mode);
                let mut stream = start_offering(&p, &[user(&text)], &both()).await;
                for _ in 0..2 {
                    let (_, _, reply) = next_call(&mut stream).await;
                    answer(reply, &text, false);
                }
                no_error(&drain(&mut stream).await);
                assert!(prompt_in(dir.path(), "in1").ends_with(&text));
                let got = got(dir.path());
                assert_eq!(got.len(), 2);
                assert!(got.iter().all(|a| told(a).0 == text));
            }
        }

        #[tokio::test]
        async fn requests_between_two_turns_are_answered_and_do_no_harm() {
            let ping = json!({"jsonrpc": "2.0", "id": 9, "method": "ping"});
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(
                dir.path(),
                &[
                    OK_RESULT,
                    "\nwhile [ ! -e go ]; do sleep 0.02; done\n",
                    &say(&request("PING", ping)),
                    &say(&call_line("CALL", "send_to")),
                    &say(r#"{"type":"result","subtype":"success","is_error":false,"result":"stale"}"#),
                    "echo > written\n",
                    &TAKE.repeat(3),
                    &say(r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"second"}}}"#),
                    OK_RESULT,
                    "\nsleep 60",
                ]
                .concat(),
            );
            let p = offering(bin, RESIDENT);
            let mut history = vec![user("one")];
            let mut stream = start_offering(&p, &history, &both()).await;
            no_error(&drain(&mut stream).await);
            drop(stream);
            std::fs::write(dir.path().join("go"), "").unwrap();
            wait_for_file(&dir.path().join("written")).await;

            history.extend([assistant("ok"), user("two")]);
            let mut stream = start_offering(&p, &history, &both()).await;
            let evs = drain(&mut stream).await;
            assert!(!evs
                .iter()
                .any(|e| matches!(e, ProviderEvent::HostedCall { .. })));
            assert_eq!(super::tests::text_of(&evs), "second");
            let got = got(dir.path());
            assert_eq!(got[0]["response"]["request_id"], "PING");
            assert!(told(&got[1]).1);
            assert_eq!(got[2]["message"]["content"][0]["text"], "two");
            assert_eq!(runs(dir.path()), 1);
        }

        #[tokio::test]
        async fn other_tools_start_a_new_conversation_with_all_of_it() {
            for mode in [RESIDENT, PER_TURN[0]] {
                let dir = tempfile::tempdir().unwrap();
                let bin = recording_stub(dir.path(), &[OK_RESULT, "\n", MORE_TURNS].concat());
                let p = offering(bin, mode);
                let mut history = vec![user("one")];
                let turn = async |history: &[Message], tools: &[ToolSpec]| {
                    let mut stream = start_offering(&p, history, tools).await;
                    no_error(&drain(&mut stream).await);
                };
                turn(&history, &both()).await;
                history.extend([assistant("ok"), user("two")]);
                // The same tools in another order are the same tools.
                let mut turned = both();
                turned.reverse();
                turn(&history, &turned).await;
                let after_two = runs(dir.path());
                assert_eq!(after_two, if mode == RESIDENT { 1 } else { 2 });

                history.extend([assistant("ok"), user("three")]);
                turn(&history, &[tool("send_to")]).await;
                let last = runs(dir.path());
                assert_eq!(last, after_two + 1);
                assert_eq!(
                    prompt_in(dir.path(), &format!("in{last}")),
                    "User: one\n\nAssistant: ok\n\nUser: two\n\nAssistant: ok\n\nUser: three"
                );
                let resumed = flag_value(dir.path(), &format!("args{last}"), "--resume");
                assert_eq!(resumed, None);
            }
        }

        /// What the condensing of the history asks: no tools, another system
        /// prompt. One child for the summary and one for what follows.
        #[tokio::test]
        async fn condensing_the_history_costs_two_starts_and_loses_nothing() {
            let system = |text: &str| Message::System {
                content: text.into(),
            };
            for mode in [RESIDENT, PER_TURN[0]] {
                let dir = tempfile::tempdir().unwrap();
                let bin = recording_stub(dir.path(), &[OK_RESULT, "\n", MORE_TURNS].concat());
                let p = offering(bin, mode);
                let turns = [
                    (vec![system("s"), user("one")], both()),
                    (vec![system("condense"), user("excerpt")], vec![]),
                    (
                        vec![system("s"), system("summary"), assistant("ok"), user("two")],
                        both(),
                    ),
                ];
                for (history, tools) in &turns {
                    let mut stream = start_offering(&p, history, tools).await;
                    no_error(&drain(&mut stream).await);
                }
                assert_eq!(runs(dir.path()), 3);
                assert_eq!(flag_value(dir.path(), "args2", "--mcp-config"), None);
                assert!(recorded(dir.path(), "args3").contains("s\nsummary\n"));
                assert_eq!(prompt_in(dir.path(), "in3"), "Assistant: ok\n\nUser: two");
            }
        }

        #[tokio::test]
        async fn a_cancelled_turn_starts_the_conversation_anew() {
            let begun = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"half"}}}"#;
            for mode in [
                RESIDENT,
                (
                    Mode::Delegation,
                    Transport::OneShot,
                    SessionMode::Persistent,
                ),
            ] {
                let dir = tempfile::tempdir().unwrap();
                // The second prompt is not answered in time.
                let second = [
                    "echo $$ > pid\n",
                    &say(begun),
                    &say(&call_line("R", "send_to")),
                    "sleep 60",
                ]
                .concat();
                let bin = recording_stub(
                    dir.path(),
                    &format!(
                        "[ $n = 2 ] && [ ! -e pid ] && {{ {second}; }}\n{OK_RESULT}\n[ $n = 1 ] && IFS= read -r line && {{ {second}; }}"
                    ),
                );
                let p = offering(bin, mode);
                let mut history = vec![user("one")];
                let mut stream = start_offering(&p, &history, &both()).await;
                no_error(&drain(&mut stream).await);
                drop(stream);

                history.extend([assistant("ok"), user("two")]);
                let mut stream = start_offering(&p, &history, &both()).await;
                let reply = loop {
                    if let Some(ProviderEvent::HostedCall { reply, .. }) = stream.next().await {
                        break reply;
                    }
                };
                drop(stream);
                assert!(reply.is_closed());
                assert_ends(dir.path()).await;
                assert!(p.session.lock().await.is_none());
                let before = runs(dir.path());

                history.extend([assistant("half"), user("three")]);
                let mut stream = start_offering(&p, &history, &both()).await;
                let evs = drain(&mut stream).await;
                no_error(&evs);
                assert!(!super::tests::text_of(&evs).contains("half"));
                assert_eq!(runs(dir.path()), before + 1);
                let last = before + 1;
                assert_eq!(
                    prompt_in(dir.path(), &format!("in{last}")),
                    "User: one\n\nAssistant: ok\n\nUser: two\n\nAssistant: half\n\nUser: three"
                );
                assert_eq!(
                    flag_value(dir.path(), &format!("args{last}"), "--resume"),
                    None
                );
            }
        }

        #[tokio::test]
        async fn notices_are_given_once() {
            let init = r#"{"type":"system","subtype":"init","mcp_servers":[{"name":"agent-cli","status":"failed"}]}"#;
            for mode in every_mode() {
                let dir = tempfile::tempdir().unwrap();
                let bin = recording_stub(
                    dir.path(),
                    &[&say(init), OK_RESULT, "\n", MORE_TURNS].concat(),
                );
                let mut p = offering(bin, mode);
                p.settings.agent_tools = Some(vec!["send_to".into(), "send_too".into()]);
                // The child has to outlive its first turn, or the second one could
                // meet it on its way out.
                for _ in 0..2 {
                    let mut stream = start_offering(&p, &[user("hi")], &both()).await;
                    // The turn goes on.
                    no_error(&drain(&mut stream).await);
                }
                let told = p.notices.0.lock().unwrap();
                assert_eq!(told.len(), 2, "{told:?}");
                assert!(told.iter().any(|n| n.contains("\"failed\"")));
                assert!(told.iter().any(|n| n.contains("\"send_too\"")));
            }
        }

        #[tokio::test]
        async fn a_refused_mcp_config_names_the_key() {
            for mode in every_mode() {
                for (tools, hinted) in [(both(), true), (vec![], false)] {
                    let dir = tempfile::tempdir().unwrap();
                    let bin = stub_bin(
                        dir.path(),
                        "echo 'You cannot dynamically configure MCP servers when an enterprise MCP config is present' >&2\nexit 1",
                    );
                    let p = offering(bin, mode);
                    let mut stream = start_offering(&p, &[user("hi")], &tools).await;
                    let evs = drain(&mut stream).await;
                    assert!(
                        matches!(&evs[0], ProviderEvent::Error { message }
                            if message.contains("agent_tools = []") == hinted),
                        "{evs:?}"
                    );
                }
            }
        }
    }
}
