# Usage Reference (`usage.md`)

## Subcommands

```text
agent-cli [--config <path>] <subcommand>
```

### Global Options

| Option | Description |
|--------|-------------|
| `--config <path>` | Config file to use. The `AGENT_CLI_CONFIG` environment variable is also accepted. When neither is set, `~/.config/agent-cli/config.toml` is read and a project-local `./.agent-cli/config.toml` (if it exists) is laid over it key by key. `--config` can be repeated. See [`doc/config.md`](config.md) §1 |
| `--setup-aiprj[=DIR]` | Set up aiprj in `DIR`, or in the current directory, and exit. It cannot be combined with a subcommand or the `run` options. See [Setting up aiprj](#setting-up-aiprj) |

### Subcommands

| Form | Purpose |
|------|---------|
| `agent-cli run [...]` | Start the REPL (default). On a terminal, sub-agents answer the prompts; see [Main agent and sub-agents](#main-agent-and-sub-agents) |
| `agent-cli one-shot <prompt>` | Run one prompt to completion, print the answer, exit — no REPL, no IPC server. It has a registry entry while it runs, but `list` does not show it and other agents cannot send to it. `--quiet` prints only the answer text; only errors, and warnings about an answer that was cut off, go to stderr. Exits 1 after an error, at the iteration limit, or if the last answer was cut off or refused (what there is of it is printed), 130 after `SIGINT`, 143 after `SIGTERM`, 129 after `SIGHUP`, 141 if nobody reads its output any more (as with `head -1` behind it). Tool calls run without a question; only a `[permissions]` deny rule stops them |
| `agent-cli spawn [...]` | Create a **detached** agent that does not depend on this process: it runs headless in its own session, self-registers as a peer, and outlives the launcher. Accepts the same options as `run`. See [Detached agents](#detached-agents) |
| `agent-cli stop <peer>` | Stop a running peer (id or name) by requesting a graceful shutdown; falls back to `SIGTERM` if the socket is unreachable |
| `agent-cli serve [...]` | Run headless (register + serve peers over IPC, no REPL). This is the target `spawn` launches; running it directly gives a foreground headless agent |
| `agent-cli list [--group <id>]` | List running peers; a `GROUP` column shows each agent's group, and `--group` filters to one group. See [Groups](#groups) |
| `agent-cli groups` | Detect and list the groups currently running as processes, with member counts. See [Groups](#groups) |
| `agent-cli send <peer> <text>` | Send a prompt to a peer and exit (does not wait for a response) |
| `agent-cli ask <peer> <text> [--timeout <secs>]` | Send a prompt to a peer, wait for its AI response, print it, and exit (default timeout 120 seconds) |
| `agent-cli providers` | Show available backend status. The eleven built-in kinds first, then each `[provider.<name>]` section of your configuration with its model and key status ([`doc/config.md`](config.md#a-provider-of-your-own-configured-providers)) |
| `agent-cli doctor` | Sanity-check config, permissions, clipboard route, MCP servers, API key or CLI binary, registry and log directories, `bash`, and the connection to the provider, which it tries with a short request. The name of a configured provider counts as known there, and a broken one is reported with its error |
| `agent-cli update [--check] [--force] [--yes] [--ref <ref>]` | Rebuild agent-cli from `main` (or `--ref`) via `cargo`. See [Updating](#updating) |
| `agent-cli setup` | Create `~/.config/agent-cli/config.toml` with the defaults if it does not exist. See [Creating the configuration](#creating-the-configuration) |
| `agent-cli config show` | Print current configuration |
| `agent-cli config edit` | Open config in `$EDITOR` |
| `agent-cli config path` | Print resolved config path |
| `agent-cli mcp list` | Connect to the configured MCP servers and list their tools. See [MCP servers](#mcp-servers) |

A command that prints, such as `list` or `providers`, ends quietly with exit code 141 if nobody reads its output any more, as in `agent-cli list | head -1`.

### `run` subcommand options

| Option | Description |
|--------|-------------|
| `--name <name>` | Agent display name |
| `--provider <kind>` | Override backend: `claude` / `claude-cli` / `codex` / `codex-cli` / `strata` / `maya` / `coralbricks` / `ollama` / `opencode` / `opencode-go` / `llama.cpp`, or the name of a `[provider.<name>]` section with `api` — a provider of your own ([`doc/config.md`](config.md#a-provider-of-your-own-configured-providers)) |
| `--model <model>` | Override model |
| `--persona <path>` | Explicit persona file path |
| `--group <id>` | Group this agent joins; detached children inherit it. Overrides the `[runtime] group` config key. See [Groups](#groups) |
| `--auto-approve-tools` | Skip y/N approval for tool invocations |
| `--exit-when-idle` | `serve`/`spawn`: end the session after the last queued input. `agent-cli spawn` launches its peer with it only when the flag is given; without it the peer keeps waiting for prompts. `[spawn] exit_when_idle` applies to the `spawn` tool, not to this command |

`spawn` and `serve` accept the same options as `run` (`--name` / `--group` / `--provider` / `--model` / `--persona` / `--auto-approve-tools` / `--exit-when-idle`). `doctor` takes `--provider` and `--model` and checks that backend and model instead of the configured ones.

## Detached agents

Every agent-cli process is already an independent peer, discovered through the
shared registry directory ([`architecture.md`](architecture.md) §1). `spawn`
lets a running agent-cli (or a one-shot command) **create** such a peer without
opening a second terminal:

```text
agent-cli spawn --name worker            # start a detached headless peer
agent-cli list                           # `worker` appears in the registry
agent-cli ask worker "summarise X"       # talk to it like any peer
agent-cli stop worker                    # ask it to shut down cleanly
```

- The child inherits the launcher's config file (hence the same
  `[runtime] registry_dir`), so it is immediately visible to `list` / `send` /
  `ask` / the `send_to` tool. Per-child overrides are limited to the `run`
  options above.
- The child runs **headless** (`serve` mode): it has no REPL and no controlling
  terminal, it self-registers, answers peer prompts over IPC, and — having no
  console to answer a y/N prompt — auto-approves tool execution.
- It is **independent**: launched in a new session (`setsid`) with detached
  stdio, it survives the launcher's exit, the launcher's `Ctrl+C`, and terminal
  hang-up. Stop it with `agent-cli stop <peer>` / `/stop <peer>` (a graceful
  IPC shutdown, falling back to `SIGTERM`), or with an OS signal. A crashed
  detached agent is reaped lazily from the registry like any other peer.
- **You can see the children a REPL spawned.** While a peer you spawned from
  that REPL is alive, it has a row above the prompt with its name and operating
  time (`peer worker · 1m05s`), below the rows of the session's own sub-agents.
  When the peer finishes, its row is gone at the next render.

From inside a REPL the same is available as `/spawn [name] [provider]` and
`/stop <peer>`. Such an agent is not one of the [sub-agents](#main-agent-and-sub-agents)
that answer your prompts: it approves its own tool calls and keeps running when
you leave. It ends by itself once it has done the work it was given; `agent-cli
spawn` without `--exit-when-idle` starts one that stays.

### Distributing work to child agents

The pattern the tools are shaped for. It needs the `spawn` tool, which is
**opt-in**: add `"spawn"` to `[tools] enabled` (`list_agents` and `stop_agent`
are already on). The interactive start does not offer `spawn`: there you
distribute work by entering several prompts. The parent in this pattern is an
agent that answers its prompts itself, for example one started with
`agent-cli spawn --name lead` and prompted with `/send lead …` or
`agent-cli ask lead "…"`.

```
1. spawn one child per task, each with its task as the spawn tool's `prompt`
   → the children work in parallel; each already knows the id of the agent
     that created it (it is in the header of that first message)
2. tell each child, in that prompt, to report its result back with
   send_to  delivery="report"
3. each result is added to the parent's conversation **without costing it a
   turn**; its conversation log gets one peer_context entry
4. ask the parent once to combine them
```

`delivery="report"` is what makes this cheap. A result sent as an ordinary
prompt makes the parent run a turn and compose an answer that has no recipient —
with four children, four wasted inferences. A report is recorded and nothing
else happens.

The alternative, `delivery="ask"`, waits for the peer's answer and returns it to
the caller; it is for questions, not results. Tool calls within one turn run
sequentially, so asking four children takes four waits one after another (each
bounded by a 120-second timeout), and a child still busy with its first task
will not answer in time. Reporting avoids the wait entirely.

A prompt that produces it, in one go:

> 2体のサブエージェントを spawn で起動して調査を分担させて下さい。各サブエージェント
> への初回プロンプトには、必ず次の指示を含めて下さい:「調査が終わったら send_to
> ツールで peer に私の agent-id を指定し delivery="report" を指定して結果を報告する
> こと」。テーマは (1) … (2) …。配布が終わったら、待たずにその旨だけ報告して下さい。

The last clause matters: without it the agent tends to collect with
`delivery="ask"`, which waits for one child at a time. What you should see in the
parent's log is one `peer_context` entry per result and **no answer between
them**; ask for the summary once they have arrived.

Reports pile up rather than wake the parent: an idle one reads them on its next
turn, normally your next prompt. A working one sees them before its next request to
the model; in an interactive start they always wait for your next prompt. For an unattended run, have each child send its
report and then a one-line doorbell prompt (`delivery="prompt"`, the text
saying just `report sent`) — the doorbell's forced turn finds the report
already in the parent's conversation and the parent acts on it immediately.
Each doorbell is one turn, so keep this for runs nobody is watching.

See [`tools.md`](tools.md) for `send_to`'s arguments and
[`architecture.md`](architecture.md) for how a report reaches the conversation.

### An agent managing its own peers

The agent can do all of this itself, through tools: `spawn` creates a peer,
`send_to` talks to it, `list_agents` shows the peers it created, and
`stop_agent` shuts one down. The two management tools are enabled by default;
`spawn` is opt-in (add it to `[tools] enabled`), because creating processes is
the impactful half.

Each agent sees and stops **only its own tree** — the peers it spawned, and the
peers those spawned. A sibling, the agent that created it, and anything from
another session are refused with a reason. `agent-cli list` / `stop` are the
unrestricted view for a person; the tools are the agent's own, narrower one.

Autonomous creation is bounded by `[spawn]` (see [`config.md`](config.md)):
`max_children` live children per agent (default 4) and `max_depth` generations
(default 2). At either limit the `spawn` tool returns an error naming the limit
and the count, and creates nothing:

```
child limit reached: 4 live child agent(s) and [spawn] max_children is 4. Stop one
with stop_agent before creating another, or reuse an existing child with send_to.
```

The bound exists because a detached peer runs headless — it auto-approves its
own tool calls — and inherits the same config file, so a `spawn`-enabled agent
produces `spawn`-enabled children. `agent-cli spawn` and `/spawn` are a person
deciding and are **not** bounded; an agent started that way is the root of its
own tree.

## Groups

A **group** is an identifier shared by agents that were launched together — a
root agent and the detached peers it spawns — so a whole cohort is recognizable
at a glance. A group is a free-form label; agents carrying the same string are in
the same group.

- **Assign** a group at launch with `--group <id>`, or set a default for every
  agent a config launches with `[runtime] group` (the flag overrides the config
  key). With neither, an agent is ungrouped and shows `-`.
- **Inherit**: a detached child inherits its launcher's group automatically, so
  the group only has to be named once at the root. `spawn`/`/spawn` and the
  `spawn` tool all propagate it; an explicit `--group` (or the tool's `group`
  argument) overrides the inherited value.
- **Recognize**: `agent-cli list` shows a `GROUP` column, and
  `agent-cli list --group <id>` lists only that group's members.
- **Detect**: `agent-cli groups` scans the live registry and lists the distinct
  groups currently running, each with its member count — a way to discover which
  cohorts exist without knowing any group id in advance. Ungrouped agents are
  reported under a `-` bucket.

```text
agent-cli spawn --group team --name lead    # start a grouped detached peer
agent-cli spawn --group team --name helper   # another member of the same group
agent-cli list --group team                  # only team members
agent-cli groups                             # team  2  lead, helper
```

With `claude-cli` and `codex-cli`, detached agents need
`agent_tools = ["send_to", "list_agents", "stop_agent"]` in the section of the
backend to reach each other through the model; without the key they get no tools of
agent-cli. The calls then run without a question. See
[`tools.md`](tools.md#tools-of-agent-cli-in-claude-code-and-codex).

A group is fixed at launch; there is no command to move a running agent between
groups.

## Updating

`agent-cli update` rebuilds an installed agent-cli from the repository. Because
agent-cli ships no prebuilt binaries and is installed by a source build (see
[Install](../README.md#install)), the update is also a source build: it runs
`cargo install --git <repo> --branch main agent-cli` into the running binary's
install prefix, then verifies the new `--version`. It therefore needs the
**Rust toolchain (`cargo`)** on `PATH` and is **Linux-only**.

```text
agent-cli update --check          # report current vs latest release; make no changes
agent-cli update                  # confirm, then build from main + replace
agent-cli update --yes            # skip the confirmation prompt
agent-cli update --ref v0.11.0    # build from a specific tag (or another branch)
agent-cli update --force          # skip the prompt and reinstall unconditionally
```

- **Without `--ref` the target is `main`**: a bare `agent-cli update` is exactly
  `agent-cli update --ref main`, so the installed binary follows the development
  branch. Pass `--ref <tag>` to pin a release.
- Because a branch carries no version to compare against, the update always
  rebuilds — there is no "already up to date" shortcut. Use `--check` first if
  you only want to know whether a newer release exists.
- `--check` prints the current version and the latest **release** and whether an
  update is available, then exits without touching the binary — safe for
  scripts/CI. It is the one path that requires the GitHub API to answer.
- Without `--check`, the command asks for confirmation (showing the from→to refs
  and the target prefix) before rebuilding. `--yes` (or `--force`) skips the
  prompt; on a non-interactive stdin the command refuses unless `--yes` is given.
- The install is delegated to `cargo install`, which builds to a temporary
  location and moves the binary into place; success is reported only after the
  new binary answers `--version`.

## Smoke test

The smoke test is not a command of `agent-cli` but a program of its source tree, so it
needs a checkout and `cargo`; if you have the installed program only, use
`agent-cli doctor`. `cargo test` alone does not start it, because stages 1 and 5 ask the
configured provider, which may cost money.

```bash
cargo test --test selftest -- [--provider <name>] [--config <path>]... [--bin <path>]
```

| Option | Description |
|--------|-------------|
| `--provider <name>` | Backend to test instead of `provider.kind`; the name of a configured provider of your own works as well |
| `--config <path>` | Configuration to use instead of the default files; repeatable, as for `agent-cli` |
| `--bin <path>` | Program to test, for example an installed one, instead of the one cargo has just built |

| Stage | What has to work |
|-------|------------------|
| 1 | The provider answers a short prompt. The answer has 60 seconds from its first character on; until then the limits of the configuration apply |
| 2 | The `bash` tool runs when the model asks for it. The model is a stand-in on 127.0.0.1 |
| 3 | A child agent, whose provider cannot be reached, answers over its socket |
| 4 | It is registered, accepts a prompt, ends with its input, and leaves neither socket nor registry entry |
| 5 | A child agent with the provider answers a prompt within 90 seconds. Skipped if stage 1 failed |

Each stage reports with `[selftest]` lines. The exit code is 0 if no stage failed, 1 if one
did, and 2 for a wrong option. The configuration is the one `agent-cli config show` prints
in the root of the checkout, so a `./.agent-cli/config.toml` there counts, and relative
paths start from there. The agents of the test keep registry, sockets and logs in a
temporary directory.

## Creating the configuration

`agent-cli setup` writes the default configuration to
`~/.config/agent-cli/config.toml` (or below `XDG_CONFIG_HOME`), if there is none. It
prints the path and the provider the file selects, `claude-cli`; it asks nothing.

`claude-cli` drives the installed Claude Code: install it and run `claude` once to log in.
No API key is needed. `agent-cli doctor` checks that the program is found, but not the
login. Claude Code runs its own tools,
without the approval and the `[permissions]` of agent-cli; see
[`doc/providers/claude-cli.md`](providers/claude-cli.md). For another provider, change
`kind` with `agent-cli config edit`, or give `--provider` for one start.

- An existing file is never changed, whatever it holds. The command says that it
  exists and exits 0. A link at that path that leads nowhere is an error.
- The file is the one that agent-cli generates by itself at a first start. That
  happens only if the current directory has no `.agent-cli/config.toml`. With such a
  file and no configuration of your own, commands end with ``missing field
  `provider` ``; `setup` works there too.
- `--config` and `AGENT_CLI_CONFIG` do not change the path, and the `run` options have
  no effect.

On a new machine, with aiprj:

```text
agent-cli --setup-aiprj    # the project: .aiprj/, .agent-cli/, .claude/, .agents/
agent-cli setup            # your own configuration
agent-cli config show      # both together
```

## Setting up aiprj

[aiprj](https://github.com/aquaxis/aiprj) gives a project rules and commands for
AI-assisted development, for agent-cli, Claude Code and Codex CLI.

```text
agent-cli --setup-aiprj              # in the current directory
agent-cli --setup-aiprj=my-project   # in another one, created if needed
```

The equals sign is required: `--setup-aiprj my-project` is an error. No
configuration is read, so this also works before agent-cli is configured; `--config`
and `AGENT_CLI_CONFIG` have no effect on it.

- **What runs.** agent-cli downloads `install.sh` of aiprj from its `main` branch and
  runs it with `sh`; the script downloads the rest. You get what is on that branch at
  that moment, and **no signature is checked**. Set `AIPRJ_BRANCH` to use another
  branch. `curl` and `tar` are needed.
- **What is installed.** `.aiprj/` (rules and `instructions.md`), `.agent-cli/`
  (`config.toml` and the commands `/setup_ai`, `/ai`, `/update_ai`, `/next_ai` and
  `/close_ai`), the same commands in `.claude/`, with a `settings.json`, and as Codex
  skills in `.agents/skills/`. Missing entries are added to `.gitignore`, among them
  `.agent-cli`, `.agents` and `.aiprj`.
- **What is replaced.** `.agent-cli/config.toml` and `.claude/settings.json`. If one
  of them exists, agent-cli names it and asks before it downloads anything; without a
  terminal it stops with an error instead. Files with the names of aiprj's own rules,
  commands and skills are replaced without a question. An existing
  `.aiprj/instructions.md` is kept.
- **What it switches on.** The installed `.agent-cli/config.toml` sets
  `auto_approve_tools = true` and has `"spawn"` in `[tools] enabled`. **When you start
  agent-cli in that directory, tools run without a question**; only `[permissions]
  deny` rules stop them. A notice says so after the setup. Edit the file to change it.
- **What is still needed.** The installed file has no `[provider]`; it comes from your
  own `~/.config/agent-cli/config.toml`. If that does not exist yet, a second notice
  says so: create it with [`agent-cli setup`](#creating-the-configuration).

If the installer fails, agent-cli reports its exit status and exits 1. Files may have
been copied by then; run the command again when the cause is gone.

agent-cli has no option to remove aiprj. The installer of aiprj does that:

```bash
curl -fsSLO https://raw.githubusercontent.com/aquaxis/aiprj/main/install.sh
sh install.sh --uninstall my-project
```

It lists what it removes and asks. All of `.aiprj/` goes, your instructions and
project documents included. `.agent-cli/config.toml` and `.claude/settings.json` stay,
**and with them the automatic approval**: delete or edit them yourself.

## MCP servers

agent-cli can act as a **Model Context Protocol (MCP) client**: it connects to
external MCP servers declared in the config file, discovers the tools they
expose, and makes those tools available to the agent alongside the built-ins.
Servers are reached over **stdio** (a launched subprocess, the default) or
**http** (Streamable HTTP to a URL). Only MCP **tools** are consumed
(not resources/prompts); it is Linux-only.

Declare servers under `[[mcp.servers]]` (see
[`doc/config.md`](config.md) `[mcp]` / `[[mcp.servers]]`):

```toml
[mcp]
init_timeout_ms = 15000            # per-server handshake/list timeout (optional)

[[mcp.servers]]
name    = "filesystem"
command = "npx"
args    = ["-y", "@modelcontextprotocol/server-filesystem", "/home/user"]
# env     = { EXAMPLE = "1" }      # merged onto the inherited environment
# cwd     = "/some/dir"
# enabled = true                   # default: true
```

On `run` / `serve`, each enabled server is launched at startup (in the
interactive start by every sub-agent for itself, when that sub-agent starts), and
every tool it advertises is registered under a namespaced name **`mcp__<server>__<tool>`**
(e.g. `mcp__filesystem__read_file`), so it never collides with a built-in or
another server. The model calls it exactly like any other tool, and the call
passes through the normal approval gate (unless `--auto-approve-tools`).

```text
agent-cli mcp list                 # connect and list each server's tools
```

### Remote (HTTP) servers

Set `transport = "http"` and a `url` to reach a server over **Streamable HTTP**
instead of launching a subprocess:

```toml
[[mcp.servers]]
name        = "remote"
transport   = "http"
url         = "https://example.com/mcp"
# headers     = { X-Example = "1" }        # static request headers
# api_key_env = "REMOTE_MCP_TOKEN"         # -> Authorization: Bearer <value>
```

agent-cli POSTs JSON-RPC to `url` and accepts either a single `application/json`
reply or a `text/event-stream` (SSE) reply, echoing the server's `Mcp-Session-Id`
on subsequent requests. Auth is via `headers` and/or `api_key_env` (Bearer);
OAuth and the legacy two-endpoint HTTP+SSE transport are not supported. HTTP
servers register and behave identically to stdio ones (`mcp__<server>__<tool>`,
same approval gate, same fail-soft handling).

A server that fails to launch/connect, handshake, or list within
`init_timeout_ms` is logged and **skipped** — the remaining servers and the
built-in tools are unaffected, and startup never aborts on a bad server. In the
interactive start the sub-agents connect the servers and the message is not on
your screen; `agent-cli mcp list` shows it. stdio
subprocesses are terminated when the session ends; an HTTP session is ended with
a best-effort `DELETE`. Use `agent-cli doctor` to see each server's reachability
and tool count. See [Troubleshooting](troubleshooting.md#mcp-issues) for common
problems.

## REPL Commands

In the REPL, lines starting with `/` are commands; everything else is a normal prompt to the active agent.

| Command | Purpose |
|---------|---------|
| `/list` | List peers (id, name, provider, model, role) |
| `/send [--report&#124;--ask] <peer> <text>` | Send to a peer: a prompt (default), a report added to its conversation with no turn, or an ask that waits for the answer. A peer that does not take the message is reported as `[error] <id> refused: …`; a sub-agent of an interactive session refuses everything but its main agent's prompts |
| `/spawn [name] [provider]` | Create a detached agent peer (see [Detached agents](#detached-agents)) that outlives this session and ends by itself once its work is done. It is not one of the session's sub-agents, does not count towards `[spawn] max_children` and approves its own tool calls |
| `/stop <peer>` | Stop a running peer (id or name), including detached agents and sub-agents. A prompt the sub-agent was working on is reported as `[failed]` |
| `/background`, `/bg` | Nothing to do: on a terminal every prompt already runs in a sub-agent, and with piped input a line is read only when no turn runs. The command says so |
| `/tools` | List the enabled tools (agent-cli's own; `claude-cli` and `codex-cli` offer only those that `agent_tools` names). In the interactive start these are the tools of the sub-agents: `spawn` is never among them, and the MCP servers are listed by name because each sub-agent connects them itself |
| `/persona` | Show this agent's persona (role / skills / description / tool restrictions / source path) |
| `/reload-persona` | Re-resolve and reload the persona file. In the interactive start it waits for the prompts entered before it and then ends the sub-agents; new ones start with the new persona, its tool lists and model included, and get the conversation. With piped input it updates the system prompt only |
| `/peer <id_or_name>` | Show a peer's persona summary |
| `/history [n]` | Show last n (default 20) user inputs |
| `/clear`, `/reset` | Forget the conversation; the persona is kept. See [Resetting Conversation History](#resetting-conversation-history-clear) |
| `/cancel` | Same as `Esc` while sub-agents work: drop the waiting prompts and cancel the latest running one |
| `/auto [on\|off\|status]` | Toggle tool-approval skip at runtime, for running sub-agents too. No argument or `status` shows the current value. Does **not** override a `[permissions]` deny rule |
| `/permissions` | Show the config files in force, the merged `[permissions]` rules, the effective `default_mode`, and any warnings |
| `/commands` | List custom slash commands with their first line and file path |
| `/reload-commands` | Re-scan the custom commands directory without restarting |
| `/help` | Show command list |
| `/quit` / `/exit` | Terminate the application |

### REPL Input Editing

When stdin is a terminal, the prompt runs in raw mode and supports in-place line editing and history browsing.

| Key | Action |
|-----|--------|
| `Enter` | Submit the line. A prompt goes to a sub-agent and the prompt line is free again at once |
| `↑` / `↓` | Browse input history (older / newer) |
| `←` / `→` | Move the cursor one character |
| `Ctrl+A` / `Home` | Move to the start of the line |
| `Ctrl+E` / `End` | Move to the end of the line |
| `Backspace` / `Delete` | Delete the character before / at the cursor |
| `Esc` | While the log is scrolled, return to the live view (the next press does the following). At the approval prompt, deny the tool and cancel the prompt of the sub-agent that asks. While a `!` command runs, stop it. While sub-agents have prompts, cancel (see [Cancelling](#cancelling)); the typed line stays. Otherwise leave history browsing or clear the line |
| `Ctrl+C` | Same as `Esc` at the approval prompt, while a `!` command runs and while sub-agents have prompts. Otherwise clear the line, and on an empty line, exit. In the scrolled view it returns to the live view and acts at once |
| `Ctrl+D` | Exit on an empty line, also while sub-agents work and at the approval prompt; ignored otherwise |
| `Tab` | Complete the slash command being typed (see below) |

Notes:

- **Draft preservation**: the line you were typing is saved when you first press `↑`, and restored when you press `↓` past the newest history entry.
- **Command candidates**: while the line starts with `/` and contains no space, the matching command names are listed on the line **above** the prompt, so the line you are typing stays put instead of being pushed around. Keep typing to narrow the list, or press `Enter` — prefix resolution is described under "Custom Slash Commands".
- **Tab completion**: `Tab` completes the command name from that same candidate list. One match completes it and adds a space, ready for an argument (`/sen` → `/send `). Several matches extend the line as far as the candidates agree (`/rel` → `/reload-`), leaving the list on screen to choose from. When there is nothing to add — no match, an already-settled name, or an argument already started — `Tab` does nothing. Built-in and custom commands complete alike.
- **Several lines at once**: pasting several lines submits each of them, so each becomes a prompt of its own, and they run at the same time.
- **Commands that wait**: `/send`, `/stop` and `/spawn` do their waiting in the background. The prompt comes back at once and the result is printed when it arrives.
- **Display width**: full-width characters (CJK) are counted as two columns, so cursor positioning stays correct in mixed-width lines.
- **TTY requirement**: raw mode is only enabled when stdin is a terminal. With piped or redirected input the REPL falls back to line-buffered reading, where the editing keys, the candidate list, `Tab` completion and the sub-agents are unavailable; tools, custom commands and peer messaging work. See [Non-interactive / Scripted Use](#non-interactive--scripted-use).

### Main Agent and Sub-Agents

Started on a terminal, agent-cli works on two levels. The process you type into is the **main agent**: it gives every prompt to a **sub-agent**, a process of its own, and reports the answer. It makes no model call itself. The prompt line stays free, so you can enter the next prompt while others are being answered.

This applies to `agent-cli` and `agent-cli run` when stdin is a terminal. In every other form one agent answers in its own process: piped or redirected input, a terminal without raw mode, `one-shot`, `serve`, and agents made with `spawn`. `agent-cli ask` and `send` only talk to a running agent; if that agent is an interactive session, a sub-agent of it does the work.

#### Who Gets a Prompt

- An idle sub-agent gets the next prompt; if several are idle, the one that answered last. Prompts entered one after another, each after the answer to the last, therefore stay with one sub-agent.
- If all are busy, a new one is started, up to `[spawn] max_children` (default 4; `0` acts as `1` here). Agents made with `/spawn` do not count.
- At the limit the prompt waits (`[queued] <text>`), and waiting prompts are taken in order.
- Prompts from other agents (`/send`, `ask`, `send_to`) are handled the same way. A prompt sent to this session by one of its own sub-agents is refused.
- Sub-agents stay for later prompts until `/clear`, `/reload-persona` or the end of the session. They are named `<name>-1`, `<name>-2`, … after `--name`, or `sub-7f3a-1` and so on without one. They have your provider, model, persona, group and working directory, but read the configuration and persona files when they start: a change to a file reaches sub-agents started after it.

**What a sub-agent knows.** It keeps its own conversation. The parts it had no share in (prompts, answers, output of `!` commands, reports from other agents) are passed along with the prompt. At most `[history] max_context_tokens` (default 24000, estimated) are passed, also with `[history] enabled = false`: the oldest entries are left out first, and a single entry that takes more than half of the limit loses its middle. The prompt itself is never shortened. Tool calls and their results are not passed on.

**Wait for an answer when the next prompt builds on it.** A prompt entered before an earlier answer has arrived goes to another sub-agent. That one is told which prompt is still in progress but does not know its answer. With `max_children = 1` each prompt waits for the one before it.

#### What You See

```text
> fix the failing test in parser.rs
> summarise the open TODOs
[answer] sub-7f3a-2 · 8.1s · summarise the open TODOs
There are three: …
⠹ peer sub-7f3a-1 · 12.4s · tool bash
>
```

- **An answer appears when it is complete**, headed `[answer] <sub-agent> · <time> · <start of the prompt>`. There is no live text, no reasoning and no tool output; `[ui] show_thinking` and `[ui] show_progress` have no effect in this start.
- `[failed] …` with the reason, or `[info] <sub-agent>: cancelled by user · …`, takes the place of `[answer]` when there is none. What the model had written by then follows as `partial answer:`, unless the sub-agent was killed.
- **A row above the prompt** for each sub-agent with a prompt: name, time since it got the prompt, and `starting`, `working`, `tool <name>`, `waiting for approval` or `cancelling`. `[n waiting]` at the end of the last of them counts the waiting prompts. When the rows need more than a third of the screen, the first are replaced by `… +N more`. Idle sub-agents have no row; `/list` shows them.
- A tool call that runs without a question prints one line, `[tool-call] <sub-agent> <tool> <arguments>`, unless `[ui] show_tool_results = false`.
- While the log is scrolled back, new messages wait and appear when you return to the live view.

#### Approving Tool Calls

A sub-agent never approves a tool call itself. Every call that no deny rule refuses goes to the main agent, where the `[permissions]` rules read at its start and `/auto` decide. If they leave it open, you are asked:

```text
[tool approval] sub-7f3a-1 bash {"command":"cargo test"}
approve? [y/N]:
```

- The first word names the sub-agent. Only `y` / `yes` runs the tool; any other answer denies it and the sub-agent goes on without it. Questions come one at a time.
- A question opens only when no key was pressed for 700 ms, so that what you are typing does not answer it. The line you were typing comes back afterwards. Until you answer, no other message is printed.
- `Esc` or `Ctrl+C` denies the tool and cancels the prompt of the sub-agent that asks; the others go on.
- If the sub-agent ends or its prompt is cancelled, the question closes with `[info] approval request withdrawn`. If the connection between the two processes is lost, the answer is no.
- `/auto on` counts for running sub-agents at once.
- A call refused by a deny rule is normally refused in the sub-agent already. You then see it only in what the model answers and in the sub-agent's log.

#### Cancelling

`Esc`, `Ctrl+C` and `/cancel` take things in this order:

1. A running `!` command is stopped (keys only: no line can be entered while it runs).
2. Your waiting prompts are dropped, a waiting `/clear` or `/reload-persona` included, and your latest running prompt is cancelled. Dropped lines stay in the input history.
3. Each further press cancels the next running prompt. Prompts of other agents are taken only when none of yours is left.

The line you are typing stays. `[info] cancelling <sub-agent>` is printed at once, and the prompt is reported as cancelled when the sub-agent has stopped. If that takes longer than 10 seconds, it is reported as cancelled and the sub-agent's process is ended. After a cancel the sub-agent is used again, except with `claude-cli`, `codex-cli` and a local `opencode` server, where a new one takes its place.

A command that `bash` or `monitor` runs is ended with everything it started; what it has changed by then stays. A command that Codex runs with `codex-cli` is not stopped by any of this: it can go on after the cancel and still change files.

#### Side Effects to Know

- **Sub-agents share the working directory.** Two that work at the same time can overwrite each other's edits. Do not give out overlapping work in parallel, or set `[spawn] max_children = 1`: prompts then run one after another, in one sub-agent.
- **More requests and connections.** Several sub-agents make model calls at the same time, a new one reads the conversation again, and each connects every configured MCP server itself.

#### Failures, Leaving and Logs

- A prompt whose sub-agent fails to start, meets a provider error or is killed is reported as `[failed]` and not sent again, since its tools may already have taken effect. The next prompt works as usual. See [Troubleshooting](troubleshooting.md#a-prompt-ends-with-failed).
- Leaving (`/quit`, `/exit`, `Ctrl+D`, `SIGTERM`, or `SIGHUP` when the terminal is closed) stops running prompts, drops waiting ones and says how many. The sub-agents get one second to end and are killed after that. No sub-agent outlives the session.
- If the main agent is killed with `SIGKILL` or crashes, the sub-agents notice the lost connection, cancel their work and end by themselves, after about 11 seconds at the latest. Their answers are lost.
- The main agent's log has the prompts, answers, errors and `!` commands. Reasoning, tool calls and results are in the log of the sub-agent. Both are at `<log_dir>/<agent-id>/<timestamp>.jsonl` (`[runtime] log_dir`, default `~/.local/share/agent-cli/logs`). `/list` shows the id of a sub-agent while it runs; afterwards look for the most recently changed directory there.

### Colours on Screen

On an interactive terminal the output is colour-coded, so the parts you wrote, the parts that say what is happening, and the parts you may skim past are told apart at a glance:

| What | Colour |
|---|---|
| Prompt symbol `> ` | cyan, bold |
| The line you are typing, and its echo on submit | bold |
| `[answer]` line | magenta, bold |
| **The answer body** | **not coloured** — it is the longest thing on screen |
| `[tool-call] <tool>` | cyan, bold |
| Tool arguments | grey |
| `[tool-result …]` (piped input only) | dark yellow |
| `[thinking]` (piped input only) | grey, dim |
| The sub-agents' status rows | cyan, dim |
| `[failed]`, `[error]` | red, bold |
| `[info]`, `[queued]`, `[auto]` | blue |
| `[tool approval]`, `approve? [y/N]:` | yellow, bold |
| The command hint above the prompt | dark yellow |
| `/history` entries | dim |
| The startup logo | a gradient of three colours of the theme (below) |
| The startup rows under it (`id`, `name`, `provider`, …) | not coloured |

Only the ANSI 16 colours are used and only as foreground colours, so your terminal's own palette decides the exact shades and the scheme works on light and dark backgrounds alike. The startup logo is the one exception: it uses true colour where the terminal has it (`COLORTERM` `truecolor` or `24bit`), the nearest of the 256 colours elsewhere, and no colour when the stream has none (`NO_COLOR`, `[ui] color = "never"`, a redirected stream).

### The startup logo

At startup agent-cli draws the framed `AGENT CLI` face, coloured by a diagonal gradient of three stops, with the version as a line under it. The layout follows the terminal's width: both words side by side from 70 columns, one under the other from 48, and the one-line form below that (or without a UTF-8 locale).

| `[ui] logo_theme` | Three stops (RGB) |
|---|---|
| `ocean` (default) | `0 245 212`, `0 150 255`, `150 90 255` |
| `ember` | `255 214 70`, `255 110 50`, `235 40 110` |
| `matrix` | `190 255 120`, `40 220 110`, `0 140 120` |

`[ui] logo_animation` picks whether the logo animates as it is drawn: `decode` (default) plays the standard animation — the decode animation (noise that turns into the letters from the top left to the bottom right) followed by the sweep animation (a band of light passing over the face), one after the other — and `none` turns the animation off. The animation plays only on a terminal with colour whose screen is wide and tall enough for the layout; the caret is hidden while it runs.

The prompt is drawn under the logo at once and stays usable while the logo animates: what you type is echoed in the prompt, and `Enter` submits the line, so the agent starts working before the animation ends. The frames are redrawn above the prompt and never land in its rows; a key does not end the animation.

Colour is decided per stream: stdout (the answer, the banner) and stderr (everything else) are judged separately, so `agent-cli run > answer.txt` from a terminal writes a clean file while the status display on screen stays coloured. Redirected output, `agent-cli serve`, `NO_COLOR` and `TERM=dumb` all produce exactly the same plain bytes as before the scheme existed. See `[ui] color` in [`doc/config.md`](config.md) to force it on or off.

### Running Shell Commands (`!`)

Type `!` followed by a command and it runs in the shell right away — no approval prompt, and nothing goes through the model to get there:

```
> !git status --short
$ git status --short
 M src/config.rs
```

While the line you are typing starts with `!`, the prompt is drawn in yellow, so you can see before pressing Enter that the line will be run rather than sent to the model. The line goes into the input history like any other, so `↑` brings back `!cargo test`.

- **The output streams as it is produced**, so a long `!cargo build` shows progress rather than appearing at the end. It is ordinary session output: wrapped, in the conversation's scrollback, and reachable with the mouse wheel.
- **The model is given the command and its output afterwards**, with your next prompt — nothing is sent to the provider until you ask something. So `!git diff` followed by "why did this break?" works without pasting anything. Set `[shell] context = false` to keep commands entirely to yourself.
- **`Esc` (or `Ctrl+C`) cancels** a running command: the whole job is stopped and the prompt comes straight back. A command that outlives `[shell] timeout_ms` (two minutes by default) is stopped the same way.
- **A non-zero exit is reported** as `[shell] exit <code>`; a successful command shows nothing but its own output.
- **While a command runs the prompt is busy**: every key except `Esc` / `Ctrl+C` is ignored until it ends, so a line typed meanwhile is not lost in the output. Sub-agents go on working, and their answers and questions appear in between. The first `Esc` stops the command, the next one cancels a prompt (see [Cancelling](#cancelling)).
- A bare `!` with nothing after it prints `usage: !<command>` and changes nothing, and leading spaces before the `!` are fine.
- **Only a line you typed here can run a command.** A prompt that arrives from a peer agent — or anything the model produces — is text, never a command: it does not pass through this part of the REPL at all. The model's own shell access is the `bash` tool, which still asks for approval.
- **`[permissions]` rules do not apply to `!`.** They gate tool calls the *model* asked for; a `!` line is your own command, so a rule there would gate you against yourself. `[permissions] deny = ["bash(rm:*)"]` stops the model running `rm` and leaves `!rm` alone. Turn `!` off entirely with `[shell] enabled = false`.

What `!` is not for: it has no terminal of its own, so interactive and full-screen programs (`vim`, `less`, `top`, `ssh`) will not work — use a separate terminal for those. Each command is its own `bash -lc`, so `!cd ..` does not carry over to the next one (`!cd build && make` does what you want). Its stdin is closed, so a command that waits for input gets EOF instead of your keystrokes.

### Scrolling Back Through the Session

Turn the mouse wheel up and the session log scrolls behind the prompt: the prompt line stays exactly where it is, still showing what you had typed and where the cursor was, and stays editable while you read. Turn the wheel back down to return; reaching the bottom puts the live view back, and so does pressing `Esc`. `Enter` returns to the live view and then sends the line as usual, and `Ctrl+C` / `Ctrl+D` return to it and then mean what they always mean.

- **The keyboard is unchanged.** `↑` / `↓` still move through the input history, the arrows still move within the line you are typing, and `Esc` / `Ctrl+C` still cancel once the view is back at the bottom. Only the wheel scrolls.
- **It works while sub-agents are busy.** The bottom line reads **`Message below`** in inverted text and background while the view is off the log's bottom, and the status rows stay above the prompt and keep counting. Answers and notices that arrive meanwhile are printed when you return to the live view. A question about a tool call takes you back to it.
- **The log is what agent-cli printed**, up to `[ui] scrollback_lines` lines (2000 by default) — the banner, your submitted lines, answers and notices. The status rows are not part of it.
- **Selecting text is agent-cli's own** — drag over the log and it is copied on release (see below). The terminal's own selection, and its own scrollback, are still available under the override your terminal uses, usually holding `Shift`; `[ui] mouse_scroll = false` gives the mouse back to the terminal entirely.
- Scrolling is drawn on the terminal's alternate screen, so returning to the live view restores the screen — and the terminal's own scrollback — exactly as it was.

### Selecting and Copying From the Log

Press the left mouse button over the session log and drag: the range is highlighted as you go, and on release it is copied to the clipboard. It works in the live view and while you are scrolled back, and a line reads out as the line it is — not as the rows your terminal happened to wrap it into.

- **What you get is plain text.** Colours are stripped, the wrapping is undone, and nothing but the characters you dragged over reaches the clipboard. A selection spanning several lines pastes as several lines. What is copied is exactly what was highlighted when you released.
- **A short line tells you what happened**: `[clip] copied 3 lines (214 bytes) to the clipboard via osc52`. A click that selects nothing prints nothing and copies nothing.
- **How it reaches the clipboard.** By default agent-cli writes it to your terminal with the OSC 52 escape sequence, so it lands on the clipboard of the machine you are *looking at* — which is what you want over SSH or from inside a container. Inside tmux both the bare and the passthrough-wrapped form are written, because tmux forwards each under a different setting (`set-clipboard on`, `allow-passthrough on`); under the stock defaults neither is forwarded. `agent-cli doctor` reports both.
- **If your terminal ignores OSC 52**, set `[ui] copy_command` to a clipboard command and the text is piped to it instead: `copy_command = "wl-copy"`, or `"xclip -selection clipboard"`. See [`doc/troubleshooting.md`](troubleshooting.md).
- **Limits.** The escape sequence has a size ceiling, so a selection over ~74 KB is refused rather than half-copied; a `copy_command` has no such limit. Only what the transcript still holds can be selected (`[ui] scrollback_lines`), and the prompt line itself is not part of the log.
- **Turning it off.** `[ui] mouse_select = false` keeps the wheel scrollback but leaves dragging to the terminal; `[ui] mouse_scroll = false` turns off both.

### Custom Slash Commands

Any `*.md` file in the commands directory becomes a slash command named after the file stem: `.agent-cli/commands/review.md` defines `/review`. Running it expands the file content and submits the result to the agent as a user prompt — the file is a prompt template, not a script.

The directory is `[runtime] commands_dir` (default `.agent-cli/commands`, resolved against the working directory). A missing directory is not an error; the REPL simply runs with built-in commands only. See [`doc/config.md`](config.md) `[runtime]`.

#### Template expansion

| Placeholder | Expands to |
|-------------|-----------|
| `$ARGUMENTS` | The entire argument string typed after the command name |
| `$1`, `$2`, … | The Nth whitespace-separated argument (1-based). Absent arguments expand to an empty string |
| `@<path>` | The contents of the referenced file. An unreadable path expands to `[error: cannot read @<path>]` |

Expansion runs once, in that order (`$` placeholders first, then `@` references), so a `$N` value that happens to contain `@path` is expanded, but `$N` inside an included file is not.

```markdown
<!-- .agent-cli/commands/review.md -->
Review the following file and list the three most severe issues.

Target: $1
Focus: $ARGUMENTS

@doc/tools.md
```

```text
> /review src/agent.rs security
```

#### Resolution rules

1. **Built-in commands win.** A custom `help.md` never shadows `/help`.
2. **Exact match** on a custom command name runs it.
3. **Prefix match**: if exactly one custom command starts with what you typed, it runs automatically and prints `[auto] /<typed> → /<resolved>`.
4. **Ambiguous prefix**: if several match, the candidates are listed and nothing is executed.
5. **No match**: `unknown command: <name>`.

#### Managing commands

```text
> /commands
  /review  Review the following file and list the three most severe issues.  [.agent-cli/commands/review.md]

> /reload-commands
[reload-commands] 1 command(s) loaded
```

`/reload-commands` re-scans the directory, so new or edited files take effect without restarting the REPL. `/help` also lists the loaded custom commands in a separate section after the built-ins.

### Skipping Tool Approval

Every tool call, MCP tools included, requests y/N approval by default. There are three ways to skip approval (any combination works):

| Method | Example | When it takes effect |
|--------|---------|---------------------|
| Config file | `[runtime] auto_approve_tools = true` | At `agent-cli` startup |
| CLI flag | `agent-cli run --auto-approve-tools` | Startup only (temporary override) |
| REPL command | `/auto on` | Immediately. `/auto off` returns to approval mode |

`/auto status` (or `/auto` with no argument) shows the current value. In approval mode, each tool request displays `[tool approval] <tool> <args>` and `approve? [y/N]:`; in the interactive start the name of the sub-agent stands before the tool. Only `y` / `yes` is accepted; anything else counts as denial, except that `Enter` on an empty line does nothing in the interactive start. Control characters, invisible characters and characters that change the text direction are shown as `\u{…}`, so that a request cannot look like something else. A request taller than the screen is followed by a line that says so.

The rules and `/auto` of the main agent decide for its sub-agents; see [Approving Tool Calls](#approving-tool-calls).

**Scope.** Approval governs the tools `agent-cli` itself runs. With `claude-cli`
and `codex-cli` these are the ones that `agent_tools` names: when Claude Code or
Codex calls `send_to`, for example, you are asked as usual. The tools Claude Code
and Codex have of their own are run inside them and reported afterwards, so
`auto_approve_tools`, `--auto-approve-tools`, `/auto`, and persona allow / deny
lists do not gate them. Restrict Claude Code with the `tools` / `allowed_tools` /
`disallowed_tools` / `permission_mode` keys — see
[`doc/providers/claude-cli.md`](providers/claude-cli.md) — and Codex with
`sandbox` / `add_dir` / `approval_policy` — see
[`doc/providers/codex-cli.md`](providers/codex-cli.md).

### Suppressing `[thinking]` Output

Claude's `thinking_delta` and Ollama's `message.thinking` (e.g. `glm-5.3-flash:cloud`) are passed to the REPL as `AgentEvent::Thinking` and rendered as `[thinking] <text>` lines with piped input. The interactive start shows no reasoning, whatever the setting; it is in the conversation log of the sub-agent. Long-reasoning models emit large amounts of thinking text, so `[ui] show_thinking` provides three levels of control:

| Value | Behavior |
|-------|----------|
| `"hidden"` | Never print `[thinking]` lines |
| `"collapsed"` (default) | Truncate each delta to a single line: "first 80 chars + `...`" |
| `"expanded"` | Print the full thinking text verbatim |

Unknown values (e.g. `"verbose"`) fall back to `"collapsed"`. Changes take effect on next `agent-cli` restart; runtime toggling is not supported. See [`doc/config.md` §8](config.md#8-ui-display-mode) for details.

### `[info]` Messages in the REPL

`[info]` lines give status information; errors use `[error]` and `[failed]`. Common messages in the interactive start:

| Message | Meaning |
|---------|---------|
| `[info] cancelling <sub-agent>` | The cancellation was passed on; the report follows |
| `[info] <sub-agent>: cancelled by user · …` | The prompt was cancelled |
| `[info] <sub-agent> is still stopping; …` | You cancelled again before the sub-agent had stopped |
| `[info] <sub-agent> did not stop within 10 s; …` | Its process is ended. What it was doing may have taken effect |
| `[info] nothing to cancel` | `/cancel` with no prompt running or waiting |
| `[info] N queued lines dropped (still in the input history)` | A cancel dropped what was waiting |
| `[info] conversation cleared (N entries removed; persona retained)` | `/clear` / `/reset` was carried out |
| `[info] persona reloaded from …` | `/reload-persona` was carried out |
| `[info] <sub-agent> has ended; …` | An idle sub-agent ended, by `/stop` for example. Nothing is lost: the next one gets the conversation |
| `[info] approval request withdrawn` | The call that was asked about is no longer wanted |
| `[info] peer prompt received from …` | Another agent sent a prompt; a sub-agent takes it |
| `[info] <sub-agent>: [provider.…] …: the answer was cut off …` | An answer reached a limit; its complete tool calls run and the prompt goes on |

With piped input the agent of the process reports for itself, for example:

| Message | Trigger |
|---------|---------|
| `[info] system prompt updated` | `/reload-persona` replaced the system prompt |
| `[info] conversation history cleared (N message(s) removed; persona retained)` | `/clear` / `/reset` |
| `[info] max tool-use iterations reached` | The tool_use iteration count reached `[runtime] max_tool_iterations` (default 24). In the interactive start this ends the prompt as `[failed]`. `one-shot` prints it as an error on stderr and exits 1. |

`max tool-use iterations reached` is a guard mechanism that activates when the AI keeps cycling through `tool_use → tool result → tool_use → ...` without reaching a conclusion (`agent/turn.rs::process_turn` applies `self.config.runtime.max_tool_iterations.max(1)`). The cap is configurable (default 24, min 1, max `u32::MAX`). For meaning and workarounds, see `doc/troubleshooting.md` "When `[info] max tool-use iterations reached` appears"; for tuning the value, see `doc/config.md` section `[runtime]`.

## Use Cases

### 1. Standalone chat (claude)

```bash
export ANTHROPIC_API_KEY="sk-ant-..."
agent-cli run --provider claude
```

### 2. Local LLM (ollama)

```bash
ollama serve &
agent-cli run --provider ollama --model glm-5.3-flash:cloud
```

### 3. Local Claude Code CLI (claude-cli)

Uses the `claude` CLI installed on the machine as the backend, with no API key —
Claude Code brings its own authentication.

```toml
[provider]
kind = "claude-cli"

[provider.claude-cli]
# bin   = "claude"   # executable name (resolved on PATH) or an absolute path
# model = "opus"     # omit to use Claude Code's own default
```

```bash
agent-cli run --provider claude-cli
```

In the default `mode = "delegation"` Claude Code runs its own tools inside its
own process, without agent-cli's approval prompt; with `mode = "gateway"` it has
none. In delegation mode and the interactive start it can also call three tools of
agent-cli, `send_to`, `list_agents` and `stop_agent`, so that it reaches your other
agents. Those calls do go through the approval prompt:

```text
> ask worker how far the tests are
[tool approval] sub-7f3a-1 send_to {"delivery":"ask","peer":"worker","text":"How far are the tests?"}
approve? [y/N]:
```

With piped input, `one-shot`, `serve` and detached agents nothing is offered unless
you write `agent_tools`. The key also offers more of the tools, or none. It works the same way with
`codex-cli`. See [`doc/tools.md`](tools.md#tools-of-agent-cli-in-claude-code-and-codex)
and [`doc/providers/claude-cli.md`](providers/claude-cli.md).

### 4. Two-process coordination (claude x ollama)

```toml
# Share registry_dir in both configs
[runtime]
registry_dir = "/tmp/agent-cli/team"
```

```bash
# Terminal A
agent-cli run --provider claude --name alice

# Terminal B
agent-cli run --provider ollama --model glm-5.3-flash:cloud --name bob
```

From terminal A:

```text
> /list
agent-01HX...    alice    claude    claude-opus-5-5    General-purpose assistant
agent-01HY...    bob      ollama    glm-5.3-flash:cloud      General-purpose assistant

> /send bob "Give me a one-line review from B's perspective"
delivered to agent-01HY...
```

Terminal B shows `[info] peer prompt received from agent-01HX...`, and one of its sub-agents answers it like a typed prompt.

Options on `/send` choose the delivery: `--report` (or `--ask`, `--prompt`) before or after the peer name, matching the `send_to` tool's `delivery` parameter.

```text
> /send bob --report "found the leaking fd"
reported to agent-01HY... (added to its conversation; it runs no turn and sends no answer)

> /send alice --ask "what did the review conclude?"
[send] asked agent-01HX... (waiting for the reply, up to 120s)
[peer reply] agent-01HX...: the review concluded that the fix is sufficient
```

`--ask` waits on its own task, so your prompt keeps accepting keys while the answer is on its way; if the peer stops first the failure says so (`peer <peer> stopped before replying (...)`), and the 120 s bound matches the tool's.

### 5. Role assignment (persona operation)

```bash
cp example/agents/reviewer.md ~/.config/agent-cli/agents/alice.md
cp example/agents/coder.md    ~/.config/agent-cli/agents/bob.md

# In separate terminals
agent-cli run --name alice    # reviewer persona auto-applied
agent-cli run --name bob      # coder persona auto-applied
```

Type `/persona` in the REPL to see the currently applied role and skills. For the full list of frontmatter keys (`role` / `skills` / `allowed_tools` / `denied_tools` / `model` / `temperature` etc.) and operational patterns, see [`doc/personas.md`](personas.md).

### 6. One-shot send from CLI

To send a short message to another agent without starting a REPL:

```bash
agent-cli send alice "stand-by"
```

This runs as an IPC client only and exits immediately. The receiving agent continues to respond.

### 7. One-shot ask from CLI (waits for the answer)

When you want the peer's answer back on stdout instead of just delivering a prompt:

```bash
agent-cli ask alice "Summarize the current design risks in three bullets"
agent-cli ask alice "Run the tests and report the failure count" --timeout 300
```

`ask` binds a temporary reply socket, sends the prompt with that address attached, and prints the response text — and nothing else — when it arrives. This makes it the form to use inside shell scripts:

```bash
risks=$(agent-cli ask alice "List the top risk in one line")
```

If an answer was cut off on the way but the turn went on, `ask` prints `warning: …` on stderr; stdout and the exit status are those of an answer. `/send --ask` shows the same lines before the reply.

Differences from `send`:

| | `send` | `ask` |
|---|--------|-------|
| Waits for the answer | No | Yes |
| Output | `delivered to <agent-id>` | The peer's response text |
| Failure mode | Peer not found, or the peer refuses | The same, a timeout (default 120 s, `--timeout`), or a turn that failed or was cancelled: the reason goes to stderr, nothing to stdout, and the exit status is 1 |

The peer must already be running. If it needs tools to answer, someone has to answer its approval prompt; for unattended use start it with `agent-cli spawn` or with `--auto-approve-tools`.

### 8. Configuration switching

```bash
agent-cli --config ./project-a.toml run --name proj-a
agent-cli --config ./project-b.toml run --name proj-b
```

If `registry_dir` is different, they run in completely isolated environments.

## Non-interactive / Scripted Use

`agent-cli run` does not require a terminal. When stdin is a pipe or a file, the
REPL reads it line by line, so a complete question-and-answer cycle can be driven
from the command line alone. The process answers by itself here, without
[sub-agents](#main-agent-and-sub-agents), and prints the answer as it is
produced.

```bash
echo "Explain Rust ownership in three lines" | agent-cli run
```

Rules:

- **One input line is one prompt.** Use a heredoc to ask several questions in
  sequence; they share one conversation, so later questions can refer to earlier
  answers.
- **The answer is never truncated.** After a prompt is submitted the input loop
  stops reading stdin until the turn completes, so end-of-input is only noticed
  once the agent is idle again. The process then shuts down on its own.
- Lines beginning with `/` are still commands, so `printf '/tools\n' | agent-cli run` works too.

```bash
agent-cli run --provider claude <<'EOF'
Summarize the architecture of this repository
Which module owns tool approval?
EOF
```

### Letting tools run

Tools work exactly as they do interactively — only line editing and the inline
suggestion require a terminal. The one thing to plan for is approval:

```bash
echo "Count the .rs files under src with bash and answer with the number only" \
  | agent-cli run --auto-approve-tools
```

`--auto-approve-tools` (or `[runtime] auto_approve_tools = true`) is the
supported way to run tools unattended. Without it, approval answers are read
from the *same* stdin, which is workable but fragile:

- While an approval is pending, the next input line is consumed as the answer.
  Only `y` / `yes` approves; anything else denies.
- If you supply **more** `y` lines than there were tool calls, the surplus lines
  are read afterwards as ordinary prompts and sent to the model.
- If input ends while an approval is still pending, the call is denied as part
  of shutdown.

All this is about the tools `agent-cli` runs itself. With `claude-cli`, which the
generated configuration selects, Claude Code runs its own: allow them with
`permission_mode` or `allowed_tools` in `[provider.claude-cli]`.

Since the number of tool calls is not predictable, prefer `--auto-approve-tools`
for scripted runs, and restrict what the agent may do up front rather than by
withholding approval. There are two ways to do that, and they answer different
questions:

- **`[permissions]` in `config.toml`** — per call, by argument: `deny` refuses a
  matching call **even under `--auto-approve-tools`**, which is what makes it
  the right gate for an unattended run. `bash(rm:*)` stops the call without
  taking `bash` away.
- **A persona's `denied_tools`** — whole tool, for the session: the agent simply
  does not have it.

See [`doc/config.md` §12](config.md#12-permissions-allow-and-deny-rules) and
[`doc/personas.md`](personas.md).

### Getting clean output

A piped `run` still prints the startup header, the `> ` prompt markers, and
`tracing` log lines alongside the answer. For scripts that need the response
text only, run a persistent agent and query it with `ask`:

```bash
agent-cli run --name worker --auto-approve-tools &
answer=$(agent-cli ask worker "Run the tests and report the failure count" --timeout 300)
```

## Input History

User prompts **and executed slash commands** are persisted to `<runtime.log_dir>/history.txt`, one entry per line. They are reloaded on next startup and can be viewed with `/history [n]`.

- Built-in commands (`/help`, `/tools`, …) and custom commands are both recorded, with their arguments. `/quit` and `/exit` are the only exceptions — they terminate before the entry is written.
- A command executed through prefix matching is stored under its resolved name: typing `/rev` and having it resolve to `/review` records `/review`.
- Consecutive duplicates are collapsed into a single entry.
- With the default `runtime.log_dir = "~/.local/share/agent-cli/logs"`, history lives at `~/.local/share/agent-cli/logs/history.txt`.
- The in-memory limit is the last 200 entries. The file is append-only.
- If you enter sensitive information, delete it from the history file manually.

## Resetting Conversation History (`/clear`)

To reset the conversation context (System / User / Assistant / ToolResult) sent to the LLM each turn, run `/clear` (or its alias `/reset`).

- The system prompt (derived from the persona) is kept.
- In the interactive start, `/clear` waits for the prompts entered before it (`[queued] /clear`), then forgets the conversation and ends the sub-agents: `[info] conversation cleared (N entries removed; persona retained)`. What you enter after it waits too and starts with an empty conversation.
- With piped input it removes the User / Assistant / ToolResult messages: `[info] conversation history cleared (N message(s) removed; persona retained)`.
- To change the persona itself, use `/reload-persona` in combination.
- With `claude-cli` and `codex-cli`, `/clear` also starts a new conversation in the program behind the backend, which otherwise keeps a session of its own.
- `/clear` does not delete the conversation logs at `<log_dir>/<agent-id>/<timestamp>.jsonl`; you can review them later.