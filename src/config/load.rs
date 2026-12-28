//! Reading the configuration, and the file that is written when there is none.

use std::fs::File;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use tempfile::{NamedTempFile, PersistError};

use super::layers::{canonicalize_aliases, merge, ConfigSource};
use super::Config;
use crate::error::{AppError, Result};

pub(super) const DEFAULT_CONFIG: &str = r#"# agent-cli configuration

[provider]
# Backend to use: "claude" | "claude-cli" | "codex" | "codex-cli" |
# "strata" | "maya" | "coralbricks" | "ollama" | "opencode" |
# "opencode-go" | "llama.cpp"
kind = "claude-cli"

[provider.claude]
model       = "claude-opus-4-7"
api_key_env = "ANTHROPIC_API_KEY"
base_url    = "https://api.anthropic.com"
thinking    = true
# Opt-in: Anthropic prompt caching (system + tools + conversation tail).
# prompt_cache = true

[provider.claude-cli]
# Drives the locally installed Claude Code CLI (`claude`) as a backend. No API
# key: it uses whatever authentication Claude Code itself already has.
# bin       = "claude"       # executable name (resolved via PATH) or full path
# model     = "opus"         # --model; omit to use Claude Code's own default
# mode      = "delegation"   # "delegation" (Claude Code runs its own tools)
#                            # | "gateway"  (no tools, except those of
#                            #               agent-cli named in agent_tools)
# transport = "stream"       # "stream" (token streaming) | "oneshot"
# session   = "persistent"   # "persistent" | "ephemeral" (delegation only)
# tools              = ["Bash", "Read"]  # --tools; [] = no tools at all
# allowed_tools      = ["Bash(git *)"]   # --allowed-tools
# disallowed_tools   = ["WebFetch"]      # --disallowed-tools
# agent_tools        = ["send_to", "list_agents", "stop_agent"]
#                                        # agent-cli's own tools Claude Code may
#                                        # call; "mcp" = those of [mcp] servers,
#                                        # "all" = every one, [] = none. This is
#                                        # the default in the interactive start;
#                                        # piped input, one-shot, serve, "gateway"
#                                        # and tools = [] have none by default
# permission_mode    = "auto"            # --permission-mode
# turn_timeout_secs  = 900
# max_budget_usd     = 1.0               # --max-budget-usd
# system_prompt_mode = "append"          # "append" | "replace"
# extra_args         = []                # passed through verbatim

[provider.codex-cli]
# Drives the locally installed OpenAI Codex CLI as a backend: one resident
# `codex app-server` child that exchanges JSON in both directions.
# No API key: it uses whatever authentication Codex itself already has (e.g. a
# ChatGPT login). Delegation only — codex runs its own tools inside its own
# sandbox. The tools of agent-cli named in agent_tools run in agent-cli, outside
# that sandbox and under [permissions].
# bin        = "codex"              # executable name (resolved via PATH) or path
# model      = "gpt-5.1"            # omit to use Codex's own default
# transport  = "app-server"         # "app-server" (JSON-RPC both ways)
#                                   # | "items" (one `codex exec --json` per
#                                   # turn: the prompt goes in as text)
#                                   # | "oneshot" (the same, but only the last
#                                   # message is delivered, at the end)
# app_server = true                 # older spelling of transport = "app-server"
# session    = "persistent"         # "persistent" (resume the codex thread)
#                                   # | "ephemeral" (sessionless)
# sandbox           = "workspace-write"  # read-only|workspace-write|danger-full-access
# add_dir           = []                 # further directories codex may write to
# agent_tools       = ["send_to", "list_agents", "stop_agent"]
#                                        # agent-cli's own tools codex may call;
#                                        # "mcp" = those of [mcp] servers, "all" =
#                                        # every one, [] = none. This is the
#                                        # default in the interactive start; piped
#                                        # input, one-shot and serve have none by
#                                        # default, "items" and "oneshot" never
# approval_policy   = "never"            # requests for approval are refused
# bypass_sandbox_and_approvals = false   # no sandbox and no approvals (dangerous)
# skip_git_repo_check = true             # false needs "items" or "oneshot"
# turn_timeout_secs = 900
# extra_args        = []                 # "app-server" takes -c, --enable, --disable
#                                        # and --strict-config; others need "items"

[provider.codex]
model       = "gpt-4.1"
api_key_env = "OPENAI_API_KEY"
base_url    = "https://api.openai.com/v1"
# Keyless OpenAI-compatible endpoints need no api_key_env: with none set,
# agent-cli sends no Authorization header at all. A shortcut exists for the
# Strata local engine (github.com/Niko1221/Strata):
# --- Strata (locom) ---
# Shortcut: set kind = "strata" above — base_url (`http://127.0.0.1:8080/v1`)
# and model (`strata`) are auto-populated and no key is configured. Override
# any field in [provider.strata]; [provider.codex] is not read for it.

# Maya, a local engine (github.com/mw00/project-maya). kind = "maya" alone is
# enough: these are the defaults. No key is sent unless api_key_env is set.
# [provider.maya]
# model    = "maya"
# base_url = "http://127.0.0.1:8080/v1"

# CoralBricks, a hosted service (coralbricks.ai). kind = "coralbricks" alone is
# enough: these are the defaults. The variable of api_key_env has to be set.
# [provider.coralbricks]
# model       = "coralbricks/glm-5.4-value"
# base_url    = "https://inference.coralbricks.ai/v1"
# api_key_env = "CORALBRICKS_API_KEY"

[provider.ollama]
model    = "glm-5.1:cloud"
base_url = "http://127.0.0.1:11434"

[provider.opencode]
# --- Local mode ---
# Point base_url at a running `opencode serve` (no api_key_env needed).
model    = "claude-sonnet-4-5"
base_url = "http://127.0.0.1:4096"
# --- Cloud mode (OpenCode Zen) ---
# Set api_key_env to the environment variable holding your key.
# A resolved key selects cloud mode automatically.
# api_key_env = "OPENCODE_API_KEY"
# base_url    = "https://opencode.ai/zen/v1"
# --- Cloud mode (OpenCode Go) ---
# Shortcut: set kind = "opencode-go" above — base_url, api, model and
# api_key_env are auto-populated. Or set them manually:
# api_key_env = "OPENCODE_API_KEY"
# base_url    = "https://opencode.ai/zen/go/v1"
# api         = "openai"
# Go serves open-weight models only; list them with GET {base_url}/models.
# model       = "qwen3.8-max"
# Cloud wire format: "openai" (default, /chat/completions) or
# "anthropic" (/messages). Use the matching base_url (e.g. the "go" endpoints
# https://opencode.ai/zen/go/v1).
# api = "anthropic"
# Cloud only: the x-opencode-session id sent with every request. Generated
# per process when unset — set it only to pin one id across restarts.
# session_id = "ses_my_stable_id"
# Opt-in (local mode only): reuse one server session across turns.
# persistent_session = true

# A provider of your own: a [provider.<name>] section that carries the key `api`
# is one. The four keys below are the whole of it: model and base_url are
# required, api is "openai" or "anthropic", and api_key_env is optional on the
# openai wire and required on the anthropic one. kind = "<name>" or
# --provider <name> selects the provider.
#[provider.example]
#model       = "some-model"
#base_url    = "https://example.invalid/v1"
#api         = "openai"
#api_key_env = "EXAMPLE_API_KEY"
# Select it with kind = "example" or --provider example.

[provider."llama.cpp"]
model    = "default"
base_url = "http://127.0.0.1:8080"
# Optional sampling knobs (omit any => the llama.cpp server's own default).
# Names mirror the llama-cli flags shown after each comment.
# max_tokens     = 1024   # -n / --n-predict
# temperature    = 0.2    # --temp
# top_k          = 80     # --top-k
# top_p          = 0.95   # --top-p
# min_p          = 0.05   # --min-p
# repeat_penalty = 1.05   # --repeat-penalty
# repeat_last_n  = 64     # --repeat-last-n
# seed           = 0      # --seed

[runtime]
auto_approve_tools = false
log_dir            = "~/.local/share/agent-cli/logs"
registry_dir       = ""
agents_dir         = "~/.config/agent-cli/agents"
persona_file       = ""
commands_dir       = ".agent-cli/commands"   # custom slash commands (*.md)
# Max tool-use iterations per turn (default 24, minimum 1).
# max_tool_iterations = 24
# Shared group id for agents this config launches; --group overrides it and
# detached children inherit it (`agent-cli list --group <id>` / `agent-cli groups`).
# group             = ""

[tools]
# `spawn` (create detached peers of your own) is the one built-in left out: it
# is opt-in because creating processes is more impactful than the rest. Add it
# here to offer it, and see [spawn] below for the limits that bound it.
enabled = ["bash", "read", "write", "send_to", "list_agents", "stop_agent", "monitor", "edit", "glob", "grep", "websearch", "webfetch"]

[tools.bash]
timeout_ms    = 120000
max_output_kb = 256

# Web search (opt-in network tool). Without endpoint / api_key_env the tool
# returns a configuration error instead of failing silently.
# [tools.websearch]
# api_key_env = "TAVILY_API_KEY"
# endpoint    = "https://api.tavily.com/search"
# provider    = "tavily"

[ui]
show_thinking    = "collapsed"
# Activity line + spinner/elapsed while a turn runs (interactive terminals only).
show_progress    = true
# Print the [tool-call] and [tool-result] lines on screen.
show_tool_results = true
# Colour the output: "auto" (terminals only, honours NO_COLOR) / "always" / "never".
color            = "auto"
# Scroll the session log with the mouse wheel, keeping the prompt line pinned.
mouse_scroll     = true
# Lines of output kept for scrolling back (0 disables the wheel scrollback).
scrollback_lines = 2000
# Drag over the log to select it; releasing copies the selection as plain text.
# Shift-drag still gives the terminal its own selection.
mouse_select     = true
# Where a copied selection goes. Empty = the terminal's own clipboard via OSC 52
# (works over SSH); set a command to pipe it instead, e.g. "wl-copy".
copy_command     = ""
# The colour theme of the startup logo: "ocean", "ember" or "matrix".
logo_theme       = "ocean"
# The animation of the startup logo: "decode", "sweep", "glitch", "flow",
# "random" or "none".
logo_animation   = "decode"

[spawn]
# How many live children the `spawn` *tool* may give one agent (0 disables it).
# `agent-cli spawn` and the REPL's /spawn are not bounded by these, and these
# have no effect until "spawn" is in [tools] enabled.
max_children = 4
# How deep a chain of tool-spawned agents may go.
max_depth    = 2
# Whether those agents end by themselves once their work is done.
exit_when_idle = true

# [permissions]
# Per-call rules for tools the model asks to run. Whole section is optional:
# with no rules and no default_mode, every call falls through to the y/N prompt
# exactly as it did before this section existed.
#
# A rule is `tool` (every call of it) or `tool(pattern)`. Patterns come in three
# shapes: `bash(git:*)` matches a command whose leading words are `git`;
# `webfetch(domain:github.com)` matches the URL's host; anything else is a glob
# over the tool's one gated argument — `command` for bash/monitor, `file_path`
# for read/write/edit, `path` for glob/grep, `peer` for send_to,
# `agent` for stop_agent.
#
# `deny` outranks `allow`, outranks `default_mode`, and outranks
# `auto_approve_tools` / `/auto on`. A deny that a flag can switch off is not a
# deny. These are a guardrail against mistakes, not a sandbox: `bash(rm:*)`
# does not stop `/bin/rm`, `sh -c rm`, or `cd x && rm -rf /`.
#
# deny = [
#   "bash(rm -rf ~*)",      # unrecoverable
#   "bash(rm -rf /**)",
#   "bash(npm publish:*)",  # a mistaken publish cannot be taken back
#   "read(.env*)",          # secrets would land in the conversation log
# ]
# allow = [
#   "bash(git:*)",
#   "read(**)",
# ]
# default_mode = "ask"      # "ask" (default) | "allow" | "deny"

[shell]
# Run `!<command>` typed at the prompt (no approval: it is your own command).
enabled       = true
timeout_ms    = 120000
# How much of the output the model is given (the screen always shows all of it).
max_output_kb = 256
# Hand the command and its output to the model as context.
context       = true

[history]
# Opt-in hybrid window management. When disabled (default), the full
# conversation is replayed verbatim each turn (unchanged behavior).
enabled            = false
max_context_tokens = 24000
keep_recent_turns  = 6

# Model Context Protocol (MCP) servers. Each enabled server is connected at
# startup, over stdio or HTTP; its tools are registered as mcp__<name>__<tool>.
# Of MCP only the tools are supported. Example:
# [mcp]
# init_timeout_ms = 15000            # per-server handshake/list timeout
#
# [[mcp.servers]]                    # stdio server (a launched subprocess)
# name    = "filesystem"
# command = "npx"
# args    = ["-y", "@modelcontextprotocol/server-filesystem", "/home/user"]
# # env     = { EXAMPLE = "1" }      # merged onto the inherited environment
# # cwd     = "/some/dir"
# # enabled = true                   # default: true
#
# [[mcp.servers]]                    # http server (Streamable HTTP)
# name        = "remote"
# transport   = "http"
# url         = "https://example.com/mcp"
# # headers     = { X-Example = "1" }         # static request headers
# # api_key_env = "REMOTE_MCP_TOKEN"          # -> Authorization: Bearer <value>
"#;

/// Write `DEFAULT_CONFIG` to `path` unless something is there, be it a link that
/// leads nowhere. Returns whether it was written. The file appears complete or
/// not at all, where the file system can do that, and one that another process puts
/// there meanwhile is kept.
pub fn write_default(path: &Path) -> std::io::Result<bool> {
    write_default_by(path, |file, path| file.persist_noclobber(path))
}

/// [`write_default`] with the step that gives the complete file its name.
pub(super) fn write_default_by(
    path: &Path,
    persist: impl FnOnce(NamedTempFile, &Path) -> std::result::Result<File, PersistError>,
) -> std::io::Result<bool> {
    if path.symlink_metadata().is_ok() {
        return Ok(false);
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::Builder::new()
        // What an ordinary new file gets; the umask applies.
        .permissions(std::fs::Permissions::from_mode(0o666))
        .tempfile_in(dir)?;
    file.write_all(DEFAULT_CONFIG.as_bytes())?;
    match persist(file, path) {
        Ok(_) => Ok(true),
        Err(e) if e.error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(e) => {
            // Some file systems have neither hard links nor a rename that replaces
            // nothing. Any other cause stops this attempt as well.
            drop(e);
            create_new(path, |file| file.write_all(DEFAULT_CONFIG.as_bytes()))
        }
    }
}

/// Create `path` and have `write` fill it, unless something is there. A file that
/// could not be filled is removed again.
pub(super) fn create_new(
    path: &Path,
    write: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    let mut file = match File::create_new(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e),
    };
    if let Err(e) = write(&mut file) {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(true)
}

/// Read and merge every layer of `source`.
///
/// The merge happens on `toml::Value`, before `Config` is deserialized, so
/// every section gets the layering behaviour without its own merge code.
///
/// `DEFAULT_CONFIG` is written out **only when no layer exists at all** and none
/// was explicit. A project-local file must not cause a user-level file to be
/// created, and a `[permissions]` section must never appear that nobody wrote —
/// which is why the block `DEFAULT_CONFIG` ships is commented out.
///
/// A layer named with `--config` has to exist, whatever the others do: its deny
/// rules would otherwise be missing without a word.
pub fn load(source: &ConfigSource) -> Result<Config> {
    if source.from_explicit {
        if let Some(missing) = source.layers.iter().find(|p| !p.exists()) {
            return Err(AppError::ConfigNotFound(missing.clone()));
        }
    }
    let present: Vec<&PathBuf> = source.layers.iter().filter(|p| p.exists()).collect();

    if present.is_empty() {
        let target = source
            .layers
            .first()
            .cloned()
            .ok_or_else(|| AppError::config("no configuration path to generate"))?;
        if !write_default(&target)? {
            if target.exists() {
                // Another process was faster.
                return load(source);
            }
            // A link to a file that is not there yet: it is written through.
            std::fs::write(&target, DEFAULT_CONFIG)?;
        }
        tracing::info!(target: "agent_cli::config", path = %target.display(), "default config generated");
        let cfg: Config = toml::from_str(DEFAULT_CONFIG)?;
        return Ok(cfg);
    }

    let mut merged: Option<toml::Value> = None;
    for path in present {
        let raw = std::fs::read_to_string(path)?;
        let value: toml::Value = toml::from_str(&raw)
            .map_err(|e| AppError::config(format!("{}: {e}", path.display())))?;
        let (value, renames) = canonicalize_aliases(value, path);
        for rename in &renames {
            tracing::info!(target: "agent_cli::config", file = %path.display(), rename, "renamed legacy key to its canonical spelling");
        }
        merged = Some(match merged {
            Some(base) => merge(base, value),
            None => value,
        });
    }
    let merged = merged.expect("at least one layer was present");
    let chain = source
        .layers
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let cfg: Config = merged
        .try_into()
        .map_err(|e| AppError::config(format!("merged configuration ({chain}): {e}")))?;
    Ok(cfg)
}
