//! The settings of `[provider.claude-cli]`, and the arguments they make for
//! `claude`.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use crate::ai::cli_child;
use crate::ai::hosted::{CLAUDE_ALLOW_RULE, MCP_SERVER};
use crate::config::ProviderEntry;
use crate::error::{AppError, Result};

const DEFAULT_TURN_TIMEOUT_SECS: u64 = 900;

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
    pub(super) fn from_entry(entry: &ProviderEntry, bin: PathBuf) -> Result<Self> {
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
    pub(super) fn no_tools(&self) -> bool {
        self.mode == Mode::Gateway || self.tools.as_ref().is_some_and(|t| t.concat().is_empty())
    }

    /// Whether agent-cli's tools may be offered: those `agent_tools` names, or
    /// the default ones where Claude Code has tools of its own.
    pub(super) fn may_offer(&self) -> bool {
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
    pub(super) fn incremental(&self) -> bool {
        self.mode == Mode::Delegation && self.session == SessionMode::Persistent
    }

    /// True when `--include-partial-messages` is in effect, i.e. assistant
    /// text arrives as deltas. Without it the `result` line carries the text.
    pub(super) fn partial_messages(&self) -> bool {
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
