//! The settings of `[provider.codex-cli]`: read, checked, and the wire chosen.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};

use super::SessionAction;
use crate::ai::cli_child;
use crate::config::ProviderEntry;
use crate::error::{AppError, Result};

const DEFAULT_TURN_TIMEOUT_SECS: u64 = 900;
/// Delegation must run commands; codex's own default is read-only, which
/// would block every tool it tries to run for the agent.
pub(super) const DEFAULT_SANDBOX: &str = "workspace-write";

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
pub(super) fn first_exec_only_arg(args: &[String]) -> Option<&str> {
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
pub(super) fn args_set_approval_policy(args: &[String]) -> bool {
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
pub(super) fn approval_param(raw: &str) -> Value {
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

/// The wire as `transport` names it; `None` when it is not written.
fn written_transport(entry: &ProviderEntry) -> Result<Option<Transport>> {
    entry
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
        .transpose()
}

/// Settings only `codex exec` can carry out. None is dropped silently: it would
/// change what codex may do without a word.
fn exec_only_settings(entry: &ProviderEntry, extra_args: &[String]) -> Vec<String> {
    let mut exec_only = Vec::new();
    if entry.skip_git_repo_check == Some(false) {
        exec_only.push("skip_git_repo_check = false".to_string());
    }
    if let Some(arg) = first_exec_only_arg(extra_args) {
        exec_only.push(format!("extra_args (\"{arg}\")"));
    }
    exec_only
}

/// The wire that `transport`, `app_server` and the settings of `codex exec`
/// alone lead to, with a notice when only the latter decided.
fn choose_transport(
    entry: &ProviderEntry,
    written: Option<Transport>,
    exec_only: &[String],
    notices: &mut Vec<String>,
) -> Result<Transport> {
    Ok(match (written, entry.app_server.unwrap_or(false)) {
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
    })
}

/// The tools of agent-cli are for the app-server only. The wire may have been
/// chosen by another setting, so the message says what to change about that,
/// too.
fn check_agent_tools(
    entry: &ProviderEntry,
    transport: Transport,
    written: bool,
    exec_only: &[String],
) -> Result<()> {
    if transport == Transport::AppServer || entry.agent_tools.as_ref().is_none_or(|t| t.is_empty())
    {
        return Ok(());
    }
    let name = if transport == Transport::OneShot {
        "oneshot"
    } else {
        "items"
    };
    let (why, remedy) = if written {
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
    Err(AppError::provider(
        "codex-cli",
        format!(
            "[provider.codex-cli] agent_tools conflicts with transport = \"{name}\"{why}: \
             `codex exec` cannot call the tools of agent-cli.\n  \
             Remove agent_tools or set it to [], or {remedy}."
        ),
    ))
}

/// What to tell about an `approval_policy` the app-server gets in other words.
fn on_failure_notice(entry: &ProviderEntry) -> Option<String> {
    let policy = entry.approval_policy.as_deref()?;
    (policy.trim().trim_matches(['"', '\'']) == "on-failure").then(|| {
        "[provider.codex-cli] approval_policy = \"on-failure\" is sent as \"on-request\": \
         the codex app-server does not know it any more."
            .to_string()
    })
}

impl Settings {
    pub(super) fn from_entry(entry: &ProviderEntry, bin: PathBuf) -> Result<Self> {
        let written = written_transport(entry)?;
        let extra_args = entry.extra_args.clone().unwrap_or_default();
        let exec_only = exec_only_settings(entry, &extra_args);
        let mut notices = Vec::new();
        let transport = choose_transport(entry, written, &exec_only, &mut notices)?;
        check_agent_tools(entry, transport, written.is_some(), &exec_only)?;
        let bypass = entry.bypass_sandbox_and_approvals.unwrap_or(false);
        if transport == Transport::AppServer && !bypass {
            notices.extend(on_failure_notice(entry));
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
            app_server: entry.app_server.unwrap_or(false),
            agent_tools: entry.agent_tools.clone(),
            notices,
        })
    }

    /// Whether codex can be offered tools of agent-cli at all.
    pub(super) fn offers_tools(&self) -> bool {
        self.transport == Transport::AppServer
            && self.agent_tools.as_ref().is_none_or(|t| !t.is_empty())
    }

    /// The sandbox in effect.
    pub(super) fn sandbox_in_effect(&self) -> &str {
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
    pub(super) fn session_action(&self, resume: Option<&str>) -> SessionAction {
        match (self.persistent(), resume) {
            (true, Some(id)) => SessionAction::Resume(id.to_string()),
            (true, None) => SessionAction::New,
            (false, _) => SessionAction::None,
        }
    }
}
