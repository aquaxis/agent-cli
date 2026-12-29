use std::path::PathBuf;

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "agent-cli",
    version,
    about = "Standalone multi-agent CLI with Claude Code-equivalent functionality",
    long_about = None,
    before_help = concat!("Usage reference: ", env!("CARGO_PKG_REPOSITORY"), "/blob/main/doc/usage.md")
)]
pub struct Cli {
    /// Config file to use, replacing the default chain. Repeatable: later files
    /// override earlier ones. When unspecified, resolves in order:
    /// AGENT_CLI_CONFIG -> ~/.config/agent-cli/config.toml overlaid with
    /// ./.agent-cli/config.toml.
    #[arg(long, global = true, env = "AGENT_CLI_CONFIG", value_delimiter = None, num_args = 1)]
    pub config: Vec<PathBuf>,

    /// Set up aiprj (https://github.com/aquaxis/aiprj) in DIR, or in the
    /// current directory, and exit. Downloads the installer of aiprj and runs
    /// it; asks before an existing .agent-cli/config.toml or
    /// .claude/settings.json is replaced. Needs `curl` and `tar`, and no
    /// configuration. Not to be combined with a subcommand or startup options.
    #[arg(
        long,
        value_name = "DIR",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = ".",
        conflicts_with = "RunArgs"
    )]
    pub setup_aiprj: Option<PathBuf>,

    /// REPL startup options (available even when subcommand is omitted).
    #[command(flatten)]
    pub run_args: RunArgs,

    #[command(subcommand)]
    pub command: Option<Command>,
}

impl Cli {
    /// Refuse a subcommand beside `--setup-aiprj`, for which clap has no rule.
    pub fn checked(self) -> Result<Self, clap::Error> {
        if self.setup_aiprj.is_some() && self.command.is_some() {
            return Err(Self::command().error(
                ErrorKind::ArgumentConflict,
                "--setup-aiprj cannot be used with a subcommand; \
                 to name a directory, write --setup-aiprj=DIR",
            ));
        }
        Ok(self)
    }
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Start REPL and begin conversation as one agent
    Run,

    /// Run one prompt to completion and print the answer, then exit: no REPL
    /// and no IPC server. It enters itself into the registry while it runs, but
    /// `list` does not show it and other agents cannot send to it. Takes the
    /// same `--provider` / `--model` / `--persona` / `--auto-approve-tools`
    /// startup options as `run`. Exits non-zero after an
    /// error, a signal or the limit of tool iterations.
    OneShot {
        /// The prompt to run
        prompt: String,
        /// Print only the answer text: no notices on stderr, errors excepted
        #[arg(long)]
        quiet: bool,
    },

    /// Run headless: register and serve peers over IPC without an interactive
    /// REPL. This is the target a detached `spawn` launches; it can also be run
    /// directly to get a foreground headless agent.
    Serve {
        /// Set by an interactive agent-cli on the sub-agents it starts: take
        /// prompts from it alone, over stdin, and ask it about tool calls.
        #[arg(long, hide = true)]
        sub_agent: bool,
    },

    /// Spawn a detached agent-cli process that does not depend on this one:
    /// it runs in its own session, self-registers as a peer, and outlives the
    /// launcher. Stop it later with `stop`.
    Spawn,

    /// Stop a running peer by sending a graceful shutdown request (falls back
    /// to SIGTERM by pid on transport failure).
    Stop {
        /// Destination agent-id or display name
        peer: String,
    },

    /// List running peers
    List {
        /// Only list agents in this group
        #[arg(long)]
        group: Option<String>,
    },

    /// Detect and list the groups currently running as processes
    Groups,

    /// Send a prompt to the specified peer
    Send {
        /// Destination agent-id or display name
        peer: String,
        /// Prompt text to send
        text: String,
    },

    /// Send a prompt to a running peer and print the response
    Ask {
        /// Destination agent-id or display name
        peer: String,
        /// Prompt text to send
        text: String,
        /// Reply timeout in seconds (default: 120)
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },

    /// Show available backends and configuration status
    Providers,

    /// Check configuration, API keys, backend connectivity, registry, and shell tools
    Doctor,

    /// Rebuild and replace agent-cli from `main` (a source build via `cargo`,
    /// like the installer). Use `--ref` to build another branch or a tag, or
    /// `--check` to only report whether a newer release exists.
    Update {
        /// Only report the running version against the latest release; make no changes
        #[arg(long)]
        check: bool,
        /// Skip the confirmation prompt and reinstall unconditionally
        #[arg(long)]
        force: bool,
        /// Do not prompt for confirmation before replacing the binary
        #[arg(long)]
        yes: bool,
        /// Tag (vX.Y.Z) or branch to build from [default: main]
        #[arg(long = "ref")]
        git_ref: Option<String>,
    },

    /// Write the default configuration to ~/.config/agent-cli/config.toml if
    /// there is none. An existing file is left as it is. `--config` and
    /// AGENT_CLI_CONFIG do not change the path.
    Setup,

    /// Configuration operations
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },

    /// Inspect configured MCP (Model Context Protocol) servers
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
}

#[derive(Parser, Debug, Default, Clone)]
pub struct RunArgs {
    /// Agent display name
    #[arg(long, global = true)]
    pub name: Option<String>,

    /// Group id this agent joins; detached children inherit it. Overrides the
    /// `[runtime] group` config key.
    #[arg(long, global = true)]
    pub group: Option<String>,

    /// AI backend (claude / claude-cli / codex / codex-cli / strata / maya / coralbricks / ollama / opencode / opencode-go / llama.cpp) or the name of a [provider.<name>] section with api
    #[arg(long, global = true)]
    pub provider: Option<String>,

    /// Override the backend model name
    #[arg(long, global = true)]
    pub model: Option<String>,

    /// Path to the agent persona file
    #[arg(long, global = true)]
    pub persona: Option<PathBuf>,

    /// Auto-approve tool execution without confirmation
    #[arg(long, global = true)]
    pub auto_approve_tools: bool,

    /// Serve mode: end the session when the work is done — after the last
    /// processed input, when no further input is queued. `agent-cli spawn`
    /// launches its peer with this only when the flag is given; without it
    /// the peer keeps waiting for the next prompt. The `spawn` tool follows
    /// `[spawn] exit_when_idle` (on by default) and `/spawn` always sets it.
    #[arg(long, global = true)]
    pub exit_when_idle: bool,
}

#[derive(Subcommand, Debug)]
pub enum ConfigAction {
    /// Show current configuration
    Show,
    /// Open configuration file in editor
    Edit,
    /// Show resolved configuration file path
    Path,
}

#[derive(Subcommand, Debug)]
pub enum McpAction {
    /// Connect to the configured MCP servers and list their tools
    List,
}

#[cfg(test)]
#[path = "../tests/unit/cli.rs"]
mod tests;
