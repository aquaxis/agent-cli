//! The sections of the configuration file, each with its defaults.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::theme::ColorMode;

/// `[permissions]` — what a tool may be asked to do.
///
/// This is the second of two gates and the finer one. The first decides *which
/// tools exist* (`[tools] enabled` intersected with a persona's `allowed_tools`
/// and minus its `denied_tools`) and works at whole-tool granularity. These
/// rules decide, per call, whether a tool that does exist may run with the
/// arguments the model chose.
///
/// Empty lists with no `default_mode` leave tool approval exactly as it was
/// before this section existed: everything falls through to the interactive
/// y/N prompt, which `[runtime] auto_approve_tools` may still skip.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PermissionsConfig {
    /// Rules that refuse a call outright. A `deny` outranks an `allow`, the
    /// default mode, **and** `auto_approve_tools` — a deny list that a flag can
    /// switch off is not a deny list.
    #[serde(default)]
    pub deny: Vec<String>,
    /// Rules that run a call without asking.
    #[serde(default)]
    pub allow: Vec<String>,
    /// What happens to a call no rule matched: `"ask"` (default), `"allow"` or
    /// `"deny"`. `defaultMode` is accepted as an alias so a rule set
    /// transcribed from Claude Code loads unedited.
    #[serde(default, alias = "defaultMode")]
    pub default_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderRoot {
    pub kind: String,
    #[serde(default)]
    pub claude: Option<ProviderEntry>,
    #[serde(default, rename = "claude-cli")]
    pub claude_code: Option<ProviderEntry>,
    #[serde(default)]
    pub codex: Option<ProviderEntry>,
    #[serde(default, rename = "codex-cli")]
    pub codex_code: Option<ProviderEntry>,
    #[serde(default)]
    pub strata: Option<ProviderEntry>,
    #[serde(default)]
    pub maya: Option<ProviderEntry>,
    #[serde(default)]
    pub coralbricks: Option<ProviderEntry>,
    #[serde(default)]
    pub ollama: Option<ProviderEntry>,
    #[serde(default)]
    pub opencode: Option<ProviderEntry>,
    #[serde(default, rename = "llama.cpp")]
    pub llamacpp: Option<ProviderEntry>,
    #[serde(flatten)]
    pub extras: BTreeMap<String, toml::Value>,
    /// The sections below `[provider]` that the program holds no field for and
    /// that name their wire in the key `api`: the providers of the user's own.
    /// Filled in as the configuration is read (see [`ProviderRoot::deserialize`]);
    /// not written out again, so what a file loads as stays what it was written
    /// as. [`super::Config::resolve_kind`] is the only reader.
    #[serde(skip_serializing)]
    pub configured: BTreeMap<String, ConfiguredSection>,
}

/// A section below `[provider]` the program holds no field for, as the
/// configuration tells it: either read as a [`ProviderEntry`] — the keys the
/// program knows, the rest of the section ignored — or, when a key in it has
/// the wrong type, the error that says so.
#[derive(Debug, Clone)]
#[allow(
    clippy::large_enum_variant,
    reason = "the read section is the usual case"
)]
pub enum ConfiguredSection {
    /// The section as the program knows its keys.
    Read(ProviderEntry),
    /// A key of the wrong type; the section has no effect. Read at build time,
    /// the error is told instead of a provider.
    Misread(String),
}

impl ConfiguredSection {
    /// The section, when it could be read.
    pub(super) fn entry(&self) -> Option<&ProviderEntry> {
        match self {
            Self::Read(entry) => Some(entry),
            Self::Misread(_) => None,
        }
    }

    /// The section, when it could be read.
    pub(super) fn entry_mut(&mut self) -> Option<&mut ProviderEntry> {
        match self {
            Self::Read(entry) => Some(entry),
            Self::Misread(_) => None,
        }
    }
}

/// The sections below `[provider]` that name their wire in the key `api`.
///
/// Only those are taken: a section without `api` is none of the program's
/// business and stays where it is, in `extras`, with no effect. A section that
/// does name it is read as a [`ProviderEntry`]; a key of the wrong type makes
/// it `Misread` with the error, rather than a load that fails — a configuration
/// of many providers keeps loading when one of them is broken, and the fault is
/// told when the broken one is asked for.
pub(super) fn configured_sections(
    extras: &BTreeMap<String, toml::Value>,
) -> BTreeMap<String, ConfiguredSection> {
    extras
        .iter()
        .filter_map(|(name, value)| {
            value.as_table()?.get("api")?;
            let entry = value.clone().try_into();
            Some((
                name.clone(),
                match entry {
                    Ok(entry) => ConfiguredSection::Read(entry),
                    Err(e) => ConfiguredSection::Misread(e.to_string()),
                },
            ))
        })
        .collect()
}

impl<'de> Deserialize<'de> for ProviderRoot {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        /// The keys of `[provider]` as they stand in the file.
        #[derive(serde::Deserialize)]
        struct Fields {
            kind: String,
            #[serde(default)]
            claude: Option<ProviderEntry>,
            #[serde(default, rename = "claude-cli")]
            claude_code: Option<ProviderEntry>,
            #[serde(default)]
            codex: Option<ProviderEntry>,
            #[serde(default, rename = "codex-cli")]
            codex_code: Option<ProviderEntry>,
            #[serde(default)]
            strata: Option<ProviderEntry>,
            #[serde(default)]
            maya: Option<ProviderEntry>,
            #[serde(default)]
            coralbricks: Option<ProviderEntry>,
            #[serde(default)]
            ollama: Option<ProviderEntry>,
            #[serde(default)]
            opencode: Option<ProviderEntry>,
            #[serde(default, rename = "llama.cpp")]
            llamacpp: Option<ProviderEntry>,
            #[serde(flatten)]
            extras: BTreeMap<String, toml::Value>,
        }
        let fields = Fields::deserialize(deserializer)?;
        Ok(Self {
            kind: fields.kind,
            claude: fields.claude,
            claude_code: fields.claude_code,
            codex: fields.codex,
            codex_code: fields.codex_code,
            strata: fields.strata,
            maya: fields.maya,
            coralbricks: fields.coralbricks,
            ollama: fields.ollama,
            opencode: fields.opencode,
            llamacpp: fields.llamacpp,
            extras: fields.extras.clone(),
            configured: configured_sections(&fields.extras),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProviderEntry {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub thinking: Option<bool>,
    #[serde(default)]
    pub temperature: Option<f32>,
    /// Total HTTP request timeout in seconds, including streaming. Optional —
    /// providers fall back to a generous default (≥ 900s) so cloud reasoning
    /// models (e.g. `glm-5.1:cloud`) that emit minutes of `thinking` tokens
    /// before content do not get aborted mid-stream.
    #[serde(default)]
    pub request_timeout_secs: Option<u64>,
    /// ollama only: how many times to retry a transient provider error (HTTP 503
    /// or an "overloaded" / "please retry" body) with exponential backoff before
    /// surfacing it. Optional — falls back to a small default. `0` disables retry.
    #[serde(default)]
    pub max_retries: Option<u64>,
    /// Claude only: enable Anthropic prompt caching (`cache_control`
    /// breakpoints on system / tools / conversation tail). Opt-in;
    /// `None`/absent => disabled (behavior unchanged).
    #[serde(default)]
    pub prompt_cache: Option<bool>,
    /// opencode local mode only: reuse one OpenCode `session_id` across turns
    /// and send only new turns instead of re-flattening full history. Opt-in;
    /// `None`/absent => disabled (ephemeral session per turn, unchanged).
    #[serde(default)]
    pub persistent_session: Option<bool>,
    /// opencode **cloud** mode only: pin the `x-opencode-session` id sent with
    /// every request. `None`/absent => a stable random `ses_<ulid>` per
    /// process, which is what the gateway wants (one id per conversation).
    /// Set it only to keep one id across restarts.
    #[serde(default)]
    pub session_id: Option<String>,
    /// opencode **cloud** mode only: wire format / endpoint to use.
    /// `"openai"` (default) → OpenAI-compatible `{base}/chat/completions`;
    /// `"anthropic"` → Anthropic-compatible `{base}/messages`. Ignored in
    /// local mode and by other providers.
    #[serde(default)]
    pub api: Option<String>,
    /// claude, opencode with `api = "anthropic"`, and llama.cpp
    /// (`llama-cli -n / --n-predict`): max tokens to generate, forwarded as
    /// `max_tokens`. `None`/absent => 32000 (4096 for Claude models before
    /// 3.7); with llama.cpp the server default.
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// llama.cpp only: Top-K sampling (`llama-cli --top-k`), forwarded as
    /// `top_k`. `None`/absent => server default.
    #[serde(default)]
    pub top_k: Option<u32>,
    /// llama.cpp only: Top-P (nucleus) sampling (`llama-cli --top-p`),
    /// forwarded as `top_p`. `None`/absent => server default.
    #[serde(default)]
    pub top_p: Option<f32>,
    /// llama.cpp only: Min-P sampling (`llama-cli --min-p`), forwarded as
    /// `min_p`. `None`/absent => server default.
    #[serde(default)]
    pub min_p: Option<f32>,
    /// llama.cpp only: repetition penalty (`llama-cli --repeat-penalty`),
    /// forwarded as `repeat_penalty`. `None`/absent => server default.
    #[serde(default)]
    pub repeat_penalty: Option<f32>,
    /// llama.cpp only: window for the repeat penalty
    /// (`llama-cli --repeat-last-n`), forwarded as `repeat_last_n`.
    /// `None`/absent => server default.
    #[serde(default)]
    pub repeat_last_n: Option<i32>,
    /// llama.cpp only: RNG seed (`llama-cli --seed`), forwarded as `seed`.
    /// `None`/absent => server default (non-deterministic).
    #[serde(default)]
    pub seed: Option<u64>,
    /// CLI child backends (`claude-cli`, `codex-cli`) only: the executable. A
    /// value containing a path separator is used as-is; otherwise it is
    /// resolved through `PATH`. `None`/absent => `"claude"` or `"codex"`.
    #[serde(default)]
    pub bin: Option<String>,
    /// claude-cli only: who owns the agent loop. `"delegation"` (default)
    /// lets Claude Code run its own tools; `"gateway"` passes `--tools ""` and
    /// `--strict-mcp-config` and uses it as a chat endpoint without tools.
    /// Unknown values are rejected.
    #[serde(default)]
    pub mode: Option<String>,
    /// CLI child backends only. Unknown values are rejected.
    /// claude-cli: `"stream"` (default, token-level deltas) or `"oneshot"` (one
    /// child per turn, the last result as a whole). Both exchange stream-json
    /// in both directions.
    /// codex-cli: `"app-server"` (default, one resident child, JSON-RPC in both
    /// directions), `"items"` (one `codex exec --json` child per turn) or
    /// `"oneshot"` (the same, but only the last message is delivered, at the end).
    #[serde(default)]
    pub transport: Option<String>,
    /// CLI child backends only (claude-cli: delegation mode only):
    /// `"persistent"` (default) reuses one session of the program across turns
    /// and sends only new messages; `"ephemeral"` lets it keep no session and
    /// re-sends the transcript each turn. Unknown values are rejected.
    #[serde(default)]
    pub session: Option<String>,
    /// claude-cli only: built-in Claude Code tools to enable (`--tools`).
    /// `None`/absent => flag omitted (Claude Code's own default set). An empty
    /// list adds `--strict-mcp-config`, so that no MCP tools remain either.
    /// Ignored in gateway mode, which always runs without tools.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// claude-cli only: `--allowed-tools`. `None`/absent => flag omitted.
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    /// claude-cli only: `--disallowed-tools`. `None`/absent => flag omitted.
    #[serde(default)]
    pub disallowed_tools: Option<Vec<String>>,
    /// CLI child backends only: agent-cli's own tools the program may call, by
    /// name; `"mcp"` stands for every tool of the `[mcp]` servers, `"all"` for
    /// every tool. It only narrows: `[tools] enabled`, the persona and `[mcp]`
    /// decide which tools there are. The calls run in agent-cli, under
    /// `[permissions]` and its approval. `None`/absent => `send_to`,
    /// `list_agents` and `stop_agent` in the interactive start, where a person is
    /// asked about each call. Nothing in every other start
    /// ([`super::Start::at_prompt`]), in claude-cli's gateway mode or with `tools = []`, nor in codex-cli's
    /// `items` and `oneshot`. An empty list offers nothing.
    #[serde(default)]
    pub agent_tools: Option<Vec<String>>,
    /// CLI child backends only: limit for the whole turn in seconds. On expiry the
    /// child is killed and the turn ends with an error, leaving the provider
    /// usable for the next turn. `None`/absent => 900.
    #[serde(default)]
    pub turn_timeout_secs: Option<u64>,
    /// claude-cli only: `--permission-mode`. Passed through unvalidated;
    /// Claude Code rejects unknown values itself. `None`/absent => omitted.
    #[serde(default)]
    pub permission_mode: Option<String>,
    /// claude-cli only: `--max-budget-usd`. `None`/absent => flag omitted.
    #[serde(default)]
    pub max_budget_usd: Option<f64>,
    /// claude-cli only: how the persona reaches Claude Code. `"append"`
    /// (default) uses `--append-system-prompt`; `"replace"` uses
    /// `--system-prompt`. Unknown values are rejected.
    #[serde(default)]
    pub system_prompt_mode: Option<String>,
    /// CLI child backends (`claude-cli`, `codex-cli`) only: extra CLI
    /// arguments appended verbatim. Escape hatch for flags this config does
    /// not model. The codex app-server takes `-c`/`--config`, `--enable`,
    /// `--disable` and `--strict-config` only; any other argument selects
    /// `items` when no transport is written, and is an error when the
    /// app-server is.
    #[serde(default)]
    pub extra_args: Option<Vec<String>>,
    /// codex-cli only: sandbox policy, sent with every turn.
    /// `"workspace-write"` by default — codex's own default is read-only,
    /// which would block every command delegation must run. The accepted
    /// values are codex's: `read-only` | `workspace-write` |
    /// `danger-full-access`. Passed through unvalidated; codex rejects
    /// unknown values itself.
    #[serde(default)]
    pub sandbox: Option<String>,
    /// codex-cli only: additional directories codex may write alongside the
    /// workspace (`runtimeWorkspaceRoots` for the app-server, repeated
    /// `--add-dir` flags for `codex exec`).
    #[serde(default)]
    pub add_dir: Option<Vec<String>>,
    /// codex-cli only: approval policy, passed through unvalidated.
    /// `None`/absent => `never`. Whatever codex then asks for is refused,
    /// because nobody can answer it. `on-failure` is sent to the app-server as
    /// `on-request`, since its protocol does not have it any more.
    #[serde(default)]
    pub approval_policy: Option<String>,
    /// codex-cli only: skip every approval and sandboxing (dangerous; intended
    /// for externally-sandboxed environments). The app-server gets sandbox
    /// `danger-full-access` with approval policy `never`, `codex exec` the flag
    /// `--dangerously-bypass-approvals-and-sandbox`. `None`/absent => `false`.
    #[serde(default)]
    pub bypass_sandbox_and_approvals: Option<bool>,
    /// codex-cli only: let codex run outside a trusted git directory. `true`
    /// by default — agent-cli may legitimately run codex from a directory that
    /// is not a git repository at all, and delegation is exactly the shape
    /// that must not ask before each tool; set `false` to honor codex's own
    /// trust gate. Only `codex exec` has that gate, so `false` selects `items`
    /// when no transport is written, and is an error when the app-server is.
    #[serde(default)]
    pub skip_git_repo_check: Option<bool>,
    /// codex-cli only: older spelling of the transport. `true` means
    /// `transport = "app-server"`, the default, and contradicts any other
    /// transport. `false` without a transport means `"items"`.
    #[serde(default)]
    pub app_server: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
    #[serde(default)]
    pub auto_approve_tools: bool,
    #[serde(default = "default_log_dir")]
    pub log_dir: String,
    #[serde(default)]
    pub registry_dir: String,
    #[serde(default = "default_agents_dir")]
    pub agents_dir: String,
    #[serde(default)]
    pub persona_file: String,
    /// Maximum tool-use iterations per peer prompt. Each iteration is one
    /// (LLM call → optional tool calls + their results) round. The default
    /// of 24 leaves room for design-then-debug workflows where the agent
    /// generates artifacts, runs validators, and iterates on lint feedback.
    #[serde(default = "default_max_tool_iterations")]
    pub max_tool_iterations: u32,
    /// Directory of user-defined custom slash commands (`*.md` files), resolved
    /// relative to the working directory unless absolute / `~`-expanded. Empty
    /// string falls back to the default (`.agent-cli/commands`).
    #[serde(default = "default_commands_dir")]
    pub commands_dir: String,
    /// Default group id for agents this config launches. Empty / unset means no
    /// group unless `--group` is given on the command line. Detached children
    /// inherit their launcher's effective group.
    #[serde(default)]
    pub group: Option<String>,
}

fn default_max_tool_iterations() -> u32 {
    24
}

fn default_commands_dir() -> String {
    ".agent-cli/commands".to_string()
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            auto_approve_tools: false,
            log_dir: default_log_dir(),
            registry_dir: String::new(),
            agents_dir: default_agents_dir(),
            persona_file: String::new(),
            max_tool_iterations: default_max_tool_iterations(),
            commands_dir: default_commands_dir(),
            group: None,
        }
    }
}

fn default_log_dir() -> String {
    "~/.local/share/agent-cli/logs".to_string()
}

fn default_agents_dir() -> String {
    "~/.config/agent-cli/agents".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolsConfig {
    #[serde(default = "default_tools_enabled")]
    pub enabled: Vec<String>,
    /// Bash tool tuning. `#[serde(alias = "shell")]` keeps the legacy
    /// `[tools.shell]` block loadable after the rename (its `timeout_secs`
    /// field has no equivalent and is ignored; `timeout_ms` falls back to the
    /// default).
    #[serde(default, alias = "shell")]
    pub bash: BashToolConfig,
    #[serde(default)]
    pub websearch: WebSearchConfig,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            enabled: default_tools_enabled(),
            bash: BashToolConfig::default(),
            websearch: WebSearchConfig::default(),
        }
    }
}

fn default_tools_enabled() -> Vec<String> {
    vec![
        "bash".to_string(),
        "read".to_string(),
        "write".to_string(),
        "send_to".to_string(),
        // Managing the agents this one created: listing is read-only, and
        // stopping cannot reach outside the caller's own tree, so both are on
        // by default. Creating agents (`spawn`) stays opt-in.
        "list_agents".to_string(),
        "stop_agent".to_string(),
        "monitor".to_string(),
        "edit".to_string(),
        "glob".to_string(),
        "grep".to_string(),
        "websearch".to_string(),
        "webfetch".to_string(),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BashToolConfig {
    /// Default execution timeout for the `bash` tool, in milliseconds.
    #[serde(default = "default_bash_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_bash_max_output")]
    pub max_output_kb: u64,
}

impl Default for BashToolConfig {
    fn default() -> Self {
        Self {
            timeout_ms: default_bash_timeout_ms(),
            max_output_kb: default_bash_max_output(),
        }
    }
}

fn default_bash_timeout_ms() -> u64 {
    120_000
}

fn default_bash_max_output() -> u64 {
    256
}

/// Configuration for the `websearch` tool. Network tools are opt-in: when
/// `api_key_env` / `endpoint` are absent, `websearch` returns a clear error.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WebSearchConfig {
    /// Environment variable holding the search API key.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Search endpoint URL (provider-specific).
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Search provider identifier. Only "tavily" is supported, which is also
    /// the default.
    #[serde(default)]
    pub provider: Option<String>,
}

/// Model Context Protocol (MCP) client configuration. agent-cli connects to the
/// declared servers at startup (stdio or HTTP transport), discovers their tools,
/// and registers each as `mcp__<server>__<tool>`. Omitting the section (no
/// servers) leaves behaviour unchanged.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpConfig {
    /// Declared MCP servers (`[[mcp.servers]]`).
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
    /// Per-server handshake + `tools/list` timeout in milliseconds. Applied at
    /// connect time; defaults to `default_mcp_init_timeout_ms()` when unset.
    #[serde(default)]
    pub init_timeout_ms: Option<u64>,
}

/// A single MCP server. Reached over `stdio` (a launched subprocess, the
/// default) or `http` (Streamable HTTP to `url`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Logical name; used in the tool namespace `mcp__<name>__<tool>`.
    pub name: String,
    /// Executable to launch (resolved on PATH or an absolute path). stdio only.
    #[serde(default)]
    pub command: String,
    /// Arguments passed to `command`. stdio only.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables merged onto the inherited environment. stdio only.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Working directory for the child (subject to `~`/env expansion). stdio only.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Whether this server is connected. Default: true.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Transport kind: "stdio" (default) or "http" (Streamable HTTP).
    #[serde(default)]
    pub transport: Option<String>,
    /// HTTP endpoint URL (required when `transport = "http"`). http only.
    #[serde(default)]
    pub url: Option<String>,
    /// Static request headers sent on every HTTP call. http only.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Env var whose value is sent as `Authorization: Bearer <value>`. http only.
    #[serde(default)]
    pub api_key_env: Option<String>,
}

/// Default handshake/list timeout for an MCP server (milliseconds).
pub fn default_mcp_init_timeout_ms() -> u64 {
    15_000
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiConfig {
    #[serde(default = "default_show_thinking")]
    pub show_thinking: String,
    /// Draw the progress indicator (activity line + spinner and elapsed time)
    /// while a turn runs. Ignored when the output is not an interactive
    /// terminal, where the indicator is never drawn.
    #[serde(default = "default_show_progress")]
    pub show_progress: bool,
    /// Print the `[tool-call]` and `[tool-result]` lines on screen. Turning
    /// this off silences both entirely, whatever the progress indicator is
    /// doing; the model and the conversation log still receive every call and
    /// result in full.
    #[serde(default = "default_show_tool_results")]
    pub show_tool_results: bool,
    /// Colour the terminal output: `"auto"` (colour a stream when it is an
    /// interactive terminal and `NO_COLOR` is unset), `"always"`, `"never"`.
    #[serde(default = "default_color")]
    pub color: String,
    /// Scroll the session log with the mouse wheel, keeping the prompt line
    /// pinned where it is. While this is on the terminal reports wheel, click
    /// and drag events to agent-cli: the wheel scrolls, dragging selects the
    /// log (`mouse_select`), and the terminal's own scrollback and selection
    /// stay available under its usual `Shift` override. Turning it off hands
    /// the mouse back to the terminal entirely.
    #[serde(default = "default_mouse_scroll")]
    pub mouse_scroll: bool,
    /// Lines of session output kept for scrolling back. `0` keeps none, which
    /// also disables the wheel scrollback.
    #[serde(default = "default_scrollback_lines")]
    pub scrollback_lines: usize,
    /// Select a range of the session log by dragging with the left mouse
    /// button, and copy it on release. Only has an effect while `mouse_scroll`
    /// is on — that is what puts the mouse in agent-cli's hands.
    #[serde(default = "default_mouse_select")]
    pub mouse_select: bool,
    /// Command the selected text is piped to instead of being written to the
    /// terminal as OSC 52 — e.g. `"wl-copy"` or `"xclip -selection clipboard"`.
    /// Empty (the default) uses OSC 52, which also works over SSH.
    #[serde(default)]
    pub copy_command: String,
    /// The colour theme of the startup logo: `"ocean"`, `"ember"` or
    /// `"matrix"`. An unknown name is the first, `"ocean"`.
    #[serde(default = "default_logo_theme")]
    pub logo_theme: String,
    /// The animation of the startup logo: `"decode"` (the standard animation:
    /// the decode animation followed by the sweep animation) or `"none"`. An
    /// unknown name is the default, `"decode"`.
    #[serde(default = "default_logo_animation")]
    pub logo_animation: String,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            show_thinking: default_show_thinking(),
            show_progress: default_show_progress(),
            show_tool_results: default_show_tool_results(),
            color: default_color(),
            mouse_scroll: default_mouse_scroll(),
            scrollback_lines: default_scrollback_lines(),
            mouse_select: default_mouse_select(),
            copy_command: String::new(),
            logo_theme: default_logo_theme(),
            logo_animation: default_logo_animation(),
        }
    }
}

fn default_logo_theme() -> String {
    "ocean".to_string()
}

fn default_logo_animation() -> String {
    "decode".to_string()
}

fn default_show_thinking() -> String {
    "collapsed".to_string()
}

fn default_show_progress() -> bool {
    true
}

fn default_show_tool_results() -> bool {
    true
}

fn default_color() -> String {
    "auto".to_string()
}

fn default_mouse_select() -> bool {
    true
}

fn default_mouse_scroll() -> bool {
    true
}

fn default_scrollback_lines() -> usize {
    2000
}

/// `[shell]` — running a command typed at the prompt with `!<command>`.
///
/// This is the user's own command, not a tool call the model asked for, so it
/// is not subject to the approval gate or to `[tools] enabled`; `enabled`
/// below is its only switch. The timeout and the output cap default to the
/// same values as `[tools.bash]`, so the two execution paths behave alike.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellConfig {
    /// Run `!<command>` typed at the prompt. When false, such a line is sent
    /// to the model as an ordinary prompt.
    #[serde(default = "default_shell_enabled")]
    pub enabled: bool,
    /// Give up on a command after this long and kill it.
    #[serde(default = "default_shell_timeout_ms")]
    pub timeout_ms: u64,
    /// How much of the output is handed to the model. The screen always shows
    /// all of it; this bounds only the copy that enters the conversation.
    #[serde(default = "default_shell_max_output_kb")]
    pub max_output_kb: u64,
    /// Hand the command and its output to the model as context, so the next
    /// question can refer to it without pasting.
    #[serde(default = "default_shell_context")]
    pub context: bool,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            enabled: default_shell_enabled(),
            timeout_ms: default_shell_timeout_ms(),
            max_output_kb: default_shell_max_output_kb(),
            context: default_shell_context(),
        }
    }
}

fn default_shell_enabled() -> bool {
    true
}

fn default_shell_timeout_ms() -> u64 {
    120_000
}

fn default_shell_max_output_kb() -> u64 {
    256
}

fn default_shell_context() -> bool {
    true
}

/// `[spawn]` — how far an agent may go in creating agents of its own.
///
/// These bound the **`spawn` tool**, i.e. the path the model takes on its own.
/// `agent-cli spawn` and the REPL's `/spawn` are a person deciding and are not
/// bounded; their behaviour is unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnConfig {
    /// Live direct children one agent may have. 0 disables autonomous spawning.
    #[serde(default = "default_max_children")]
    pub max_children: u32,
    /// How deep a chain of tool-spawned agents may go: with 2, a root spawns a
    /// child and that child spawns a grandchild, which may not spawn further.
    /// 0 also disables autonomous spawning.
    #[serde(default = "default_max_depth")]
    pub max_depth: u32,
    /// Whether the peers the `spawn` tool launches end their own session when
    /// their work is done (`--exit-when-idle`). The default is `true` — a
    /// fire-and-forget spawn that stands by forever would leak a process per
    /// spawn — and the tool call's own `exit_when_idle` argument can still
    /// override it per launch. `agent-cli spawn` does not read it (its peer
    /// gets the flag only when the flag is given) and `/spawn` always sets it.
    #[serde(default = "default_spawn_exit_when_idle")]
    pub exit_when_idle: bool,
}

impl Default for SpawnConfig {
    fn default() -> Self {
        Self {
            max_children: default_max_children(),
            max_depth: default_max_depth(),
            exit_when_idle: default_spawn_exit_when_idle(),
        }
    }
}

fn default_spawn_exit_when_idle() -> bool {
    true
}

fn default_max_children() -> u32 {
    4
}

fn default_max_depth() -> u32 {
    2
}

/// `[history]` — hybrid history-window management. Opt-in (`enabled = false`
/// by default); when disabled the conversation is replayed verbatim as before.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryConfig {
    /// Master switch. When false, no summarization or trimming occurs.
    #[serde(default)]
    pub enabled: bool,
    /// Approximate context budget (estimated tokens ≈ chars/4). When the
    /// estimated history exceeds this, compaction runs.
    #[serde(default = "default_max_context_tokens")]
    pub max_context_tokens: usize,
    /// Number of most-recent messages always kept (never summarized or dropped),
    /// verbatim unless a huge tool result among them has to be cut. Leading
    /// system/persona messages are always kept too.
    #[serde(default = "default_keep_recent_turns")]
    pub keep_recent_turns: usize,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_context_tokens: default_max_context_tokens(),
            keep_recent_turns: default_keep_recent_turns(),
        }
    }
}

fn default_max_context_tokens() -> usize {
    24_000
}

fn default_keep_recent_turns() -> usize {
    6
}

/// Display mode for `[ui] show_thinking`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShowThinkingMode {
    /// Do not show thinking at all.
    Hidden,
    /// Show up to the first 80 characters of each delta, truncating the rest with `...`.
    Collapsed,
    /// Show the full text as received.
    Expanded,
}

impl UiConfig {
    /// Normalize the `show_thinking` string into a `ShowThinkingMode`. Unknown values
    /// fall back to the default `Collapsed` (does not prevent startup on parse errors).
    pub fn show_thinking_mode(&self) -> ShowThinkingMode {
        match self.show_thinking.as_str() {
            "hidden" => ShowThinkingMode::Hidden,
            "expanded" => ShowThinkingMode::Expanded,
            "collapsed" => ShowThinkingMode::Collapsed,
            _ => ShowThinkingMode::Collapsed,
        }
    }

    /// Normalize the `color` string into a [`ColorMode`]. Unknown values fall
    /// back to the default `Auto`, like `show_thinking` above.
    pub fn color_mode(&self) -> ColorMode {
        ColorMode::parse(&self.color)
    }
}
