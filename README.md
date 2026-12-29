# agent-cli

`agent-cli` is a standalone Rust CLI that bundles a Claude Code-equivalent AI agent (tools / thinking / streaming REPL) into a single binary. It does not depend on tmux: each process owns exactly one agent and talks to other agents over local Unix-domain-socket IPC.

> 日本語版は [`README_ja.md`](README_ja.md) を参照してください. (The main README is in English; `README_ja.md` is the maintained Japanese translation.)

## Highlights

- Standalone — no tmux required. Just run `agent-cli` (the no-arg form is equivalent to `agent-cli run`).
- Claude Code-equivalent REPL with built-in tools and thinking, implemented from scratch — the REPL and tools never call out to the `claude` CLI. (Driving that CLI is what the separate `claude-cli` backend below does; the generated configuration selects it.)
- Main agent and sub-agents — on a terminal, the agent you type to gives every prompt to a sub-agent and reports the answer when it is complete. The prompt stays free, several prompts can run at the same time, and tool calls are still approved by you. See [Main agent and sub-agents](#main-agent-and-sub-agents).
- Eleven backends: `claude` / `claude-cli` / `codex` / `codex-cli` / `strata` / `maya` / `coralbricks` / `ollama` / `opencode` / `opencode-go` / `llama.cpp`; plus providers of your own — a `[provider.<name>]` section with `api` is one, on the OpenAI or the Anthropic wire. See [A provider of your own](#a-provider-of-your-own).
- Multi-agent coordination — separate processes exchange prompts via `/send <peer> <text>` (a report that costs the peer no turn, or an ask that waits for its answer, with `--report` / `--ask`).
- Detached agents — `agent-cli spawn` (or `/spawn`) creates a headless peer in its own session that outlives the launcher; stop it with `agent-cli stop <peer>` (or `/stop`). While a peer you spawned runs, the REPL shows a row with its name and elapsed time above the prompt.
- Groups — tag a launched cohort with `--group <id>` (detached children inherit it); filter with `agent-cli list --group <id>` and discover running cohorts with `agent-cli groups`.
- Persona files (YAML frontmatter + Markdown body) define role, skills, tool allow / deny lists, model, and temperature.
- Per-call permission rules — `[permissions]` in `config.toml` holds `deny` / `allow` lists of `tool(pattern)` rules, so "git is fine, `rm -rf ~` never" can be written down instead of being answered one y/N prompt at a time. A `deny` outranks `--auto-approve-tools` and `/auto on`, which makes it the gate that works for a headless `serve` agent. Inspect the rules in force with `/permissions`. They are a guardrail against mistakes, not a sandbox.
- Layered configuration — `~/.config/agent-cli/config.toml` is the base and `./.agent-cli/config.toml` overlays it key by key, so a project file narrows your settings instead of replacing them. `--config` is repeatable and replaces the chain; a detached agent inherits every layer.
- Built-in tools: `bash` / `read` / `write` / `send_to` / `edit` / `glob` / `grep` / `monitor` / `websearch` / `webfetch` / `list_agents` / `stop_agent`, and `spawn` as an opt-in. Approval mode can be flipped at runtime with `/auto on`.
- Custom slash commands — drop a Markdown file into `.agent-cli/commands/` and it becomes `/<name>`, with `$ARGUMENTS` / `$1`…`$N` / `@file` expansion and prefix auto-execution.
- Line editing at the prompt — `↑` / `↓` history browsing, `Ctrl+A` / `Ctrl+E`, `Esc` to clear, live command candidates shown above the prompt, and `Tab` completion for `/` commands.
- Stop a running prompt with `Esc` — it drops the prompts that wait and cancels the one entered last; once more cancels the next. The line you are typing stays, and the conversation goes on.
- Status at a glance — each working sub-agent has a row above the prompt with its name, the time since it got the prompt and what it is doing (`working`, `tool bash`, `waiting for approval`).
- Results reported without a turn — a child can hand its finished work back with `send_to delivery="report"`, which is added to the parent's conversation and costs it **no** inference: the parent shows one line per report and integrates them when you ask. Sent as a prompt (the default) the peer answers in its own session; `delivery="ask"` waits for that answer. Fan out the work, let each child report, ask once for the summary.
- Agents that manage their own agents — an agent can create a detached peer (`spawn`), talk to it (`send_to`), see the peers it created (`list_agents`) and shut one down (`stop_agent`), all as tools. (`spawn` is opt-in and not offered in the interactive start.) Each agent sees and stops **only its own tree**; anything else is refused. Autonomous creation is bounded by `[spawn]` — live children per agent and depth of the chain — so a delegating agent cannot grow a tree nobody asked for. `agent-cli spawn` / `list` / `stop` / `groups` remain the unrestricted view for a person.
- Shell commands from the prompt — type `!<command>` (as in Claude Code) and it runs in the shell straight away, with no approval prompt and no round trip through the model. The output streams into the session as it is produced, `Esc` cancels a long one, and the command and its output are handed to the model as context, so the next question can refer to what you just saw. `[shell]` configures the timeout, the context cap, and turns it off.
- Mouse-wheel scrollback — turning the wheel scrolls the session log while the **prompt line stays where it is**, still showing what you typed and still editable, also while sub-agents work; while you are scrolled back, the bottom line reads `Message below` in reverse video (inverted text and background), and answers that arrive wait until you return. Scroll back to the bottom or press `Esc` to return to the live view; `Esc` re-displays the prompt in every state. The keyboard is unchanged: `↑` / `↓` stay on the input history. `[ui] mouse_scroll` and `[ui] scrollback_lines` control it.
- Select and copy with the mouse — **drag over the log** and the range is highlighted as you go; releasing copies it to the clipboard as plain text, with the colours stripped and the terminal's wrapping undone, so a wrapped line pastes as one line. It works in the live view, while scrolled back, and **while sub-agents work**; what is copied is exactly the range highlighted at release. The text travels by OSC 52, so it reaches the clipboard of the machine you are looking at even over SSH; `[ui] copy_command` pipes it to `wl-copy` / `xclip` instead, and `[ui] mouse_select` turns it off.
- Colour-coded output — the prompt and tool names in cyan, arguments in grey, tool results in dark yellow, the answer line and the startup banner in magenta, failures and errors in red, the approval prompt in yellow, and the scroll marker (`Message below`, while the log is scrolled back) in reverse video. The answer body itself is left uncoloured. Colour is written only to streams that are terminals, honours `NO_COLOR`, and can be forced or disabled with `[ui] color`.
- The startup logo and its animation — a framed `AGENT CLI` face coloured by a diagonal gradient of three stops, with the version under it. The layout follows the terminal's width: both words side by side from 70 columns, one under the other from 48, and the one-line form below that (or without a UTF-8 locale). `[ui] logo_theme` picks `ocean` (default), `ember` or `matrix`; `[ui] logo_animation` picks whether it animates — `decode` (default: the decode animation followed by the sweep animation) or `none`. The animation plays only on a terminal with colour whose screen is wide and tall enough, and the prompt stays usable while it runs: what you type is echoed, and `Enter` submits the line, the agent starting work before the animation ends. The logo is drawn in true colour where the terminal has it, the nearest of the 256 colours elsewhere, and without colour on a stream that has none.
- Scriptable — pipe a question straight into `agent-cli run`, or query a running agent with `agent-cli ask <peer> <text>` and get just the answer on stdout. `agent-cli one-shot "<prompt>"` answers one prompt and exits — no REPL, not reachable for other agents — so scripts get exactly one answer per invocation (`--quiet` prints only the answer text, and errors on stderr).
- Answers and notices are printed above the prompt, which is redrawn with what you had typed.
- Reliable shutdown — any of `/quit`, `/exit`, `Ctrl+D`, `Ctrl+C`, `SIGTERM`, or `SIGHUP` (a closed terminal) exits and cleans up the IPC socket and registry metadata automatically, within about a second when nothing runs. Working sub-agents get one second to stop and are then ended.
- Self-diagnostics with `agent-cli doctor` and a 5-stage smoke test in the source tree, `cargo test --test selftest` (Provider OK / bash tool / IPC / subprocess registration / subprocess AI response).
- Self-update with `agent-cli update` — rebuilds from source into your install prefix, from `main` by default or from any tag/branch with `--ref`; `--check` reports the latest release without changing anything.
- Set up [aiprj](https://github.com/aquaxis/aiprj) in a project with `agent-cli --setup-aiprj[=DIR]` — runs the installer of aiprj, and asks before settings of yours are replaced. See [Setting up aiprj](#setting-up-aiprj).
- MCP client — declare external Model Context Protocol servers in `[[mcp.servers]]`; their tools are discovered at startup (by each sub-agent in the interactive start) over **stdio** (a subprocess) or **http** (Streamable HTTP to a URL) and offered to the agent as `mcp__<server>__<tool>`. Inspect them with `agent-cli mcp list`.
- Configurable tool-use loop cap via `[runtime] max_tool_iterations` (default 24, max `u32::MAX`) — see "[info] max tool-use iterations reached" below.
- Ollama `message.thinking` field is decoded as `[thinking]` (shown with piped input) for thinking-capable models such as `glm-5.3-flash:cloud`.
- Opt-in context-efficiency features (all default OFF): Claude prompt caching, opencode local persistent session, and hybrid history-window management (summarize-then-drop). See [`doc/config.md`](doc/config.md) §11.

## Supported backends

| kind | API | Default model |
|------|-----|--------------|
| claude | Anthropic Claude (Messages, SSE) | `claude-opus-4-7` |
| claude-cli | Local Claude Code CLI as a child process (no API key) | Claude Code's own |
| codex | OpenAI Chat Completions (SSE) | `gpt-4.1` |
| codex-cli | Local Codex CLI as a child process (no API key) | Codex's own default |
| strata | OpenAI Chat Completions (SSE, keyless local engine) | `strata` |
| maya | OpenAI Chat Completions (SSE, keyless local engine) | `maya` |
| coralbricks | OpenAI Chat Completions (SSE, hosted service, API key) | `coralbricks/glm-5.4-value` |
| ollama | Ollama `/api/chat` (NDJSON) | `glm-5.1:cloud` |
| opencode | OpenCode — dual mode (see below) | `claude-sonnet-4-5` |
| opencode-go | OpenCode Go cloud (auto-configured shortcut) | `qwen3.8-max` |
| llama.cpp | OpenAI-compatible `/v1/chat/completions` (SSE) | `default` |

A `[provider.<name>]` section with `api` is **a provider of your own** — additional to the eleven kinds; see [A provider of your own](#a-provider-of-your-own).

`opencode` selects its mode by API-key presence:

- **No key → local mode.** Talks to a running `opencode serve` over its native
  session API: `POST /session` → `POST /session/:id/message` (synchronous JSON).
  Default `base_url` `http://127.0.0.1:4096`.
- **Key set → cloud mode (OpenCode Zen).** Default cloud `base_url`
  `https://opencode.ai/zen/v1`, key env `OPENCODE_API_KEY`,
  `Authorization: Bearer`. The wire format is selectable via
  `[provider.opencode] api`: `"openai"` (default) →
  `POST {base_url}/chat/completions` (SSE, `[DONE]`); `"anthropic"` →
  `POST {base_url}/messages` (Anthropic SSE). Pair with the matching
  `base_url`, e.g. the "go" endpoints `https://opencode.ai/zen/go/v1`. Cloud
  requests carry a stable `x-opencode-session` id, which the Go endpoints
  require. See [`doc/providers/opencode.md`](doc/providers/opencode.md).

**`opencode-go`** is a convenience alias for OpenCode with Go-specific defaults
already filled in. Set `kind = "opencode-go"` and `api_key_env` only — the
`base_url` (`https://opencode.ai/zen/go/v1`), `api` (`"openai"`), and
`model` (`qwen3.8-max`) are auto-populated. The Go endpoint serves open-weight
models only (`claude-*` is on `.../zen/v1`); list what it serves with
`GET {base_url}/models`. You can still override any field in
`[provider.opencode]`. See the configuration example below.

**`strata`** is served the way a provider of your own is, with the defaults of
the Strata local inference engine (github.com/Niko1221/Strata) — an
OpenAI-compatible server on your own PC. Set `kind = "strata"` only —
`base_url` (`http://127.0.0.1:8080/v1`) and `model` (`strata`) are
auto-populated, and **no API key is configured**: the loopback endpoint needs
no key, so **no `Authorization` header is sent at all**. The provider is
**displayed as `strata` everywhere** — the startup banner, `agent-cli
providers`, and provider errors — not as the `codex` wire it
rides on. A Strata bound to a non-loopback host with a key passes its own
`api_key_env`. You can still override any field in `[provider.strata]`. See
[`doc/providers/strata.md`](doc/providers/strata.md).

**`maya`** connects to Project Maya (github.com/mw00/project-maya), a local
inference engine that started from Strata. `kind = "maya"` alone is enough:
`base_url` is `http://127.0.0.1:8080/v1`, `model` is `maya`, and no
`Authorization` header is sent unless you set `api_key_env`. The port is that of
Strata; to run both, give one of them another port. See
[`doc/providers/maya.md`](doc/providers/maya.md).

**`coralbricks`** connects to the hosted service of
[CoralBricks](https://www.coralbricks.ai). Set `kind = "coralbricks"` and the
environment variable `CORALBRICKS_API_KEY`; without the variable the backend does
not start. **Your prompts go to a third party and are billed.** The documents of
CoralBricks call the variable `CORAL_API_KEY`; if you have that one, set
`api_key_env = "CORAL_API_KEY"` in `[provider.coralbricks]`. See
[`doc/providers/coralbricks.md`](doc/providers/coralbricks.md).

**`claude-cli`** runs the Claude Code CLI installed on the machine and adapts
it to the provider interface, so `agent-cli` wraps it with personas, peer IPC,
logging, and custom slash commands. It needs no API key — Claude Code brings its
own authentication:

```toml
[provider]
kind = "claude-cli"

[provider.claude-cli]
mode      = "delegation"   # Claude Code runs its own tools (default)
transport = "stream"       # token-level streaming (default)
```

Two consequences are worth knowing up front: in the default `delegation` mode
Claude Code executes its own tools, and agent-cli's approval prompt is not
involved in them; and in `gateway` mode Claude Code runs without tools of its
own. In every mode both sides exchange JSON, and the prompt does not appear in
the process list. See
[`doc/providers/claude-cli.md`](doc/providers/claude-cli.md).

**`codex-cli`** runs the OpenAI Codex CLI installed on the machine and adapts
it to the provider interface the same way: Codex runs its own tools inside its
own sandbox, keeps the session in a thread of its own, and brings its own
authentication (e.g. a ChatGPT login), so no API key is needed. By default
agent-cli keeps one `codex app-server` child running and exchanges JSON with it
in both directions (JSON-RPC), with the reply streamed token by token. Codex
marks its app-server as experimental; `transport = "items"` is the way back to
one `codex exec --json` per turn, which delivers each message as a whole.
`"oneshot"` does the same but delivers only the last message, at the end.
Codex asks for no approval unless `approval_policy` says so, and since nobody
can answer, what it then asks for is refused. A shell command that Codex is
running may outlive a cancel or the end of agent-cli. There is no gateway mode
and no system-prompt setting (the persona goes in front of the first prompt).
See [`doc/providers/codex-cli.md`](doc/providers/codex-cli.md).

```toml
[provider]
kind = "codex-cli"

[provider.codex-cli]
transport = "app-server"       # JSON in both directions (default) | "items" | "oneshot"
session   = "persistent"       # Codex keeps the conversation in its own thread
sandbox   = "workspace-write"  # Codex's own default is read-only
```

**Claude Code and Codex can call tools of agent-cli**, in the interactive start
`send_to`, `list_agents` and `stop_agent`, so that they reach your other agents.
agent-cli runs these calls itself, under its `[permissions]` and approval.
`agent_tools` in the section of the backend names other tools (`"mcp"` for those
of your `[mcp]` servers, `"all"` for every one) or, with `[]`, none. Piped input,
`one-shot`, `serve` and detached agents offer nothing unless the key is written,
because a piped script would lose its next line as the answer to a question, and
the others would run the calls without one. A group of `serve` agents needs the
key to reach each other through the model. Without the key nothing is offered
either in `gateway` mode or with `tools = []`; the `"items"` and `"oneshot"`
transports of `codex-cli` cannot offer any. Two things to know: these tools run
**outside Codex's sandbox**, and they rest on interfaces that are experimental in
Codex and not fully documented in Claude Code; `agent_tools = []` is the way back.
See [`doc/tools.md`](doc/tools.md#tools-of-agent-cli-in-claude-code-and-codex).

The mandatory verification targets are `claude` and `ollama` (with model `glm-5.3-flash:cloud`).

| Capability | claude | claude-cli | codex | codex-cli | strata | maya | coralbricks | ollama | opencode | llama.cpp |
|------------|--------|-------------|-------|------------|--------|------|-------------|--------|----------|-----------|
| Streaming  | ✓ | ✓ (`transport = "stream"`) | ✓ | ✓ (token deltas; `items` whole messages; not `oneshot`) | ✓ | ✓ | ✓ | ✓ | ✓ (cloud SSE; local buffered) | ✓ |
| Tool use   | ✓ | ✓ delegation mode — run **inside** Claude Code; those in `agent_tools` by agent-cli | ✓ (function calling) | ✓ delegation — run **inside** Codex; those in `agent_tools` by agent-cli | ✓ (function calling) | ✓ (function calling, model-dependent) | ✓ (function calling, model-dependent) | ✓ (model-dependent) | ✓ cloud / ✗ local (v1) | ✓ (server-build dependent) |
| Thinking   | ✓ (`thinking_delta`) | ✓ (`transport = "stream"`) | ✗ | ✗ | ✗ | ✗ | ✗ | ✓ (model-dependent, `message.thinking`) | ✓ cloud (model-dependent) / ✗ local | ✗ |

`opencode-go` has the same capabilities as `opencode` (cloud mode); it is a config shortcut, not a separate backend.

## Install

### One-liner

```bash
curl -fsSL https://raw.githubusercontent.com/aquaxis/agent-cli/main/install.sh | sh
```

### What `install.sh` does

- Targets Linux (x86_64 / aarch64). Other platforms exit early with an error.
- Default install prefix: `$HOME/.local/bin/agent-cli`.
- If invoked from inside an `agent-cli` repository it builds local sources, otherwise it `git clone`s `AGENT_CLI_REPO` and builds.
- Existing binaries are overwritten. Your `~/.config/agent-cli/config.toml` is left alone.

| Variable | Default | Purpose |
|----------|---------|---------|
| `AGENT_CLI_REPO` | GitHub source repo | Clone source |
| `AGENT_CLI_REF` | `main` | Branch / tag / commit |
| `AGENT_CLI_PREFIX` | `$HOME/.local` | Install prefix |
| `AGENT_CLI_INSTALL_FORCE` | (unset) | Set to `1` to silence the overwrite notice |

### Build from source

```bash
git clone https://github.com/aquaxis/agent-cli.git
cd agent-cli
cargo install --path . --root "$HOME/.local"
```

## Quick start

```bash
# 1. Create the default config. An existing one is left as it is.
agent-cli setup
# => ~/.config/agent-cli/config.toml

# 2. The file selects `claude-cli`: agent-cli drives the installed Claude Code and
#    needs no API key. Install Claude Code and log in once.
claude                          # log in when asked, then leave with /exit
agent-cli doctor                # checks that it is found, not that you are logged in
# For another provider, change `kind` in the file, or use --provider as below.
agent-cli config edit

# 3. Start the REPL (the no-arg form is equivalent to `agent-cli run`).
agent-cli                       # uses provider.kind from config
# or
export ANTHROPIC_API_KEY=sk-ant-...
agent-cli run --provider claude # another one for this start: the Anthropic API

# 4. In another terminal, start a second agent on Ollama.
agent-cli run --provider ollama --model glm-5.3-flash:cloud --name bob

# 5. From the first session, send a prompt across.
> /list
> /send bob "hello from claude side"

# 6. Exit the REPL.
> /quit       # or /exit, Ctrl+D, Ctrl+C — all of them work
```

No terminal session required — a question can be answered straight from the command line:

```bash
# Pipe the question in; the answer is printed and the process exits on EOF.
echo "Explain Rust ownership in three lines" | agent-cli run

# Let the agent use tools while unattended. The option is for the tools of agent-cli;
# Claude Code (claude-cli) follows its own `permission_mode` and `allowed_tools`.
echo "Count the .rs files under src with bash" | agent-cli run --provider claude --auto-approve-tools

# Or ask an already-running agent and get only the response text back.
agent-cli ask bob "Summarize the current design risks"
```

See [`doc/usage.md`](doc/usage.md) "Non-interactive / Scripted Use" for the rules that apply (one line per prompt, approval handling, output composition).

## Configuration

Config files are TOML. Resolution order:

1. `--config <path>` (explicit, repeatable)
2. `AGENT_CLI_CONFIG` environment variable
3. Project-local `./.agent-cli/config.toml` (used only when it already exists)
4. Default `~/.config/agent-cli/config.toml`

1 or 2 replaces the others. Without them, 4 is the base and 3 is laid over it key by key.

Explicit paths must exist (no auto-creation). A project-local `.agent-cli/config.toml` in the current directory is picked up automatically when present (never auto-created; only the current directory is checked, not parents). The default path auto-generates a sensible template on first run if there is no project-local file either; `agent-cli setup` creates it whenever nothing is there yet. As a fuller starting point, [`example/config.example.toml`](example/config.example.toml) is fully commented and covers every section. Like the generated file, it selects `claude-cli`, which needs the installed Claude Code. Unlike that file, it switches on `auto_approve_tools` and the `spawn` tool: tools then run without a question.

`[provider] kind` selects the active backend; only that backend's `[provider.*]` table needs to be filled in, but you can keep several tables in one file and switch with `kind` (or `--provider`).

### Per-backend configuration examples

**claude** — Anthropic Claude (Messages, SSE):

```toml
[provider]
kind = "claude"

[provider.claude]
api_key_env  = "ANTHROPIC_API_KEY"  # name of the env var that holds the secret
model        = "claude-opus-5-5"
base_url     = "https://api.anthropic.com"   # usually leave as-is
thinking     = true                          # enable thinking blocks
# max_tokens   = 32000                        # most output tokens of one answer
# prompt_cache = true                         # opt-in Anthropic prompt caching
```

**claude-cli** — the locally installed Claude Code CLI, driven as a child process. No API key; it uses Claude Code's own authentication. Every key below is optional:

```toml
[provider]
kind = "claude-cli"

[provider.claude-cli]
bin       = "claude"       # executable name (resolved via PATH) or full path
model     = "opus"         # --model; omit for Claude Code's own default
mode      = "delegation"   # "delegation" (its own tools) | "gateway" (none of its own)
transport = "stream"       # "stream" (token streaming) | "oneshot"
session   = "persistent"   # "persistent" | "ephemeral" (delegation only)
turn_timeout_secs = 900
# tools           = ["Bash", "Read"]
# agent_tools     = ["send_to", "list_agents", "stop_agent"]  # tools of agent-cli; this default: interactive start only
# permission_mode = "auto"
# max_budget_usd  = 1.0
```

**codex** — OpenAI Chat Completions (SSE, function calling). `kind = "codex"` is the internal name; it is not OpenAI's legacy Codex model. `base_url` also works with OpenAI-compatible gateways / Azure OpenAI:

```toml
[provider]
kind = "codex"

[provider.codex]
api_key_env = "OPENAI_API_KEY"
model       = "gpt-5.6-terra"
base_url    = "https://api.openai.com/v1"
```

**ollama** — local or cloud Ollama `/api/chat` (NDJSON). No API key required:

```toml
[provider]
kind = "ollama"

[provider.ollama]
model    = "glm-5.3-flash:cloud"
base_url = "http://127.0.0.1:11434"
```

**opencode** — local mode talks to a running `opencode serve` (no key); a resolved API key automatically switches to cloud mode (OpenCode Zen):

```toml
[provider]
kind = "opencode"

# Local mode (default): a running `opencode serve`, no key needed.
[provider.opencode]
base_url = "http://127.0.0.1:4096"
model    = "claude-sonnet-5-5"
# persistent_session = true   # opt-in (local only): reuse one server session

# Cloud mode (OpenCode Zen): set api_key_env — its presence switches to cloud.
# base_url    = "https://opencode.ai/zen/v1"
# api_key_env = "OPENCODE_API_KEY"
# api         = "anthropic"   # cloud wire format: "openai" (default) | "anthropic";
#                             # pair with the matching base_url, e.g. .../zen/go/v1
```

**opencode-go** — convenience kind for OpenCode Go cloud. Auto-fills `base_url`, `api`, and `model`:

```toml
[provider]
kind = "opencode-go"

[provider.opencode]
api_key_env = "OPENCODE_API_KEY"   # only required field
# base_url, api, and model are auto-populated; override in [provider.opencode] if needed
```

**llama.cpp** — OpenAI-compatible `/v1/chat/completions` of a `llama-server`. Quote `"llama.cpp"` because the TOML key contains a dot. Built as a provider of your own is, with the kind's defaults. Sampling knobs mirror the `llama-cli` flags and are all optional (omit any → the server's own default); the same keys work on any `[provider.<name>]` section with `api = "openai"`:

```toml
[provider]
kind = "llama.cpp"

[provider."llama.cpp"]
model    = "default"
base_url = "http://127.0.0.1:8080"
# api_key_env = "LLAMACPP_API_KEY"   # optional; only for Bearer-auth builds
# max_tokens     = 1024   # -n / --n-predict : max tokens to generate
# temperature    = 0.2    # --temp
# top_k          = 80     # --top-k
# top_p          = 0.95   # --top-p
# min_p          = 0.05   # --min-p
# repeat_penalty = 1.05   # --repeat-penalty
# repeat_last_n  = 64     # --repeat-last-n
# seed           = 0      # --seed
```

### A provider of your own

A section below `[provider]` whose name is none of the eleven kinds above and
which carries the key `api` is a provider of your own: it needs no support in the
program, and the two wires it can speak are the ones the built-ins already use.

```toml
[provider]
kind = "acme"          # or: agent-cli --provider acme

[provider.acme]
model       = "some-model"
base_url    = "https://example.invalid/v1"
api         = "openai"        # "openai" = Chat Completions, "anthropic" = Messages
api_key_env = "ACME_API_KEY"  # optional on "openai", needed on "anthropic"
```

`model` and `base_url` are required and `api` must be `"openai"` or `"anthropic"`
— a section of your own has no built-in defaults, and a missing or wrong key stops the start with
an error naming the section (`[provider.acme] missing key "model"`,
`[provider.acme] api "grpc" is not "openai" or "anthropic"`; the four kinds
`strata`, `maya`, `coralbricks` and `llama.cpp` are built by the same code and
do have defaults). Without
`api_key_env`, the `"openai"` wire sends no key and the `"anthropic"` one fails
to start. A section without `api` is kept and has no effect, as before. The
generated configuration and [`example/config.example.toml`](example/config.example.toml)
show one as a commented `[provider.example]` block. See
[`doc/config.md`](doc/config.md#a-provider-of-your-own-configured-providers).

### Opt-in context-efficiency features

All default OFF; with every flag off, request bodies and history handling are byte-for-byte unchanged. See [`doc/config.md`](doc/config.md) §11.

```toml
[provider.claude]
prompt_cache = true              # Anthropic prompt caching (system + tools + tail)

[provider.opencode]
persistent_session = true        # reuse one local OpenCode session across turns

[history]
enabled            = true        # summarize-then-drop old turns when over budget
max_context_tokens = 24000
keep_recent_turns  = 6
```

To run multiple profiles in parallel, point each instance at its own `--config` file. Share `[runtime] registry_dir` if you want them to discover each other as peers.

`agent-cli config path` prints the resolved config file currently in effect. Provider HTTP error messages also include the resolved `config` line, so when in doubt you can disambiguate `~/.local/config/...` versus `~/.config/...` mistakes immediately.

See [`doc/config.md`](doc/config.md) for the full reference and [`doc/troubleshooting.md`](doc/troubleshooting.md) for common failure modes.

## Subcommands

| Command | Purpose |
|---------|---------|
| `agent-cli run` | Start the REPL (on a terminal, sub-agents answer the prompts) |
| `agent-cli spawn [...]` | Create a detached headless peer that outlives the launcher (same options as `run`) |
| `agent-cli stop <peer>` | Stop a running peer (id or name); graceful IPC shutdown, `SIGTERM` fallback |
| `agent-cli serve [...]` | Run headless (register + serve peers, no REPL) — the target `spawn` launches |
| `agent-cli one-shot <prompt>` | Run one prompt to completion, print the answer, exit — no REPL, not reachable for other agents (`--quiet` prints only the answer) |
| `agent-cli list [--group <id>]` | List running peers (with a `GROUP` column; `--group` filters to one group) |
| `agent-cli groups` | Detect and list the groups currently running, with member counts |
| `agent-cli send <peer> <text>` | Send a one-shot prompt to a peer (no response) |
| `agent-cli ask <peer> <text> [--timeout <secs>]` | Send a prompt to a peer, wait for the answer, print it (default 120 s). A failed or cancelled turn is an error |
| `agent-cli providers` | Show backend status |
| `agent-cli doctor` | Sanity-check config / API keys / connectivity / registry / `bash` |
| `agent-cli update [--check] [--force] [--yes] [--ref <ref>]` | Rebuild and replace the binary from `main` (source build via `cargo`), or from `--ref` |
| `agent-cli setup` | Create `~/.config/agent-cli/config.toml` with the defaults if it does not exist |
| `agent-cli config show` | Print current config |
| `agent-cli config edit` | Open config in `$EDITOR` |
| `agent-cli config path` | Print resolved config path |
| `agent-cli mcp list` | Connect to the configured MCP servers and list their tools |
| `agent-cli --setup-aiprj[=DIR]` | Set up aiprj in a directory. An option, not a subcommand; see [Setting up aiprj](#setting-up-aiprj) |

REPL commands inside `agent-cli run`:

| Command | Purpose |
|---------|---------|
| `/list` | List running peers |
| `/send [--report&#124;--ask] <peer> <text>` | Send to a peer: a prompt (default), a report added to its conversation with no turn, or an ask that waits for the answer. A refusal by the peer is shown |
| `/spawn [name] [provider]` | Create a detached peer that outlives this session, ends once its work is done and approves its own tool calls; not one of the session's sub-agents |
| `/stop <peer>` | Stop a running peer (id or name), detached agents and sub-agents included |
| `/background`, `/bg` | Nothing to do: prompts already run in sub-agents |
| `/tools` | List the enabled tools, and the MCP servers each sub-agent connects |
| `/persona` | Show this agent's persona (role / skills / source path) |
| `/reload-persona` | Reload the persona file once the earlier prompts are done; new sub-agents start with it and get the conversation |
| `/peer <id_or_name>` | Show a peer's persona summary |
| `/history [n]` | Show last n (default 20) user inputs |
| `/clear`, `/reset` | Once the earlier prompts are done, forget the conversation and end the sub-agents (the persona is kept) |
| `/cancel` | Drop the waiting prompts and cancel the latest running one (same as `Esc`) |
| `/auto [on\|off\|status]` | Toggle tool-approval skip at runtime, for running sub-agents too |
| `/permissions` | Show the config files in force, the merged `[permissions]` rules, the effective `default_mode`, and any warnings |
| `/commands` | List custom slash commands (name, first line, file path) |
| `/reload-commands` | Re-scan the custom commands directory |
| `/help` | Show help |
| `/quit`, `/exit` | Terminate (full aliases) |

User prompts and executed slash commands are persisted to `<runtime.log_dir>/history.txt` (last 200 entries) and reloaded on next startup; `/quit` and `/exit` are excluded. See [`doc/usage.md`](doc/usage.md) for full details.

### Main agent and sub-agents

When `agent-cli` (or `agent-cli run`) is started on a terminal, the agent you
type to does not answer itself. It gives each prompt to a **sub-agent**, a
separate process, and prints the answer when it is complete:

```text
[answer] sub-7f3a-1 · 12.4s · fix the failing test in parser.rs
The test failed because …
```

- An idle sub-agent is used again; otherwise a new one is started, up to
  `[spawn] max_children` (default 4, `0` acts as `1`). Further prompts wait
  (`[queued] …`).
- A sub-agent gets the part of the conversation it does not know along with the
  prompt, up to `[history] max_context_tokens`.
- **Wait for an answer if the next prompt builds on it.** Entered before the
  answer has arrived, the prompt goes to a sub-agent that does not know it.
- Tool calls are approved at your prompt: `[tool approval] <sub-agent> <tool>
  <args>`. The `[permissions]` rules and `/auto` of the main agent decide first.
- Text, reasoning and tool results are not shown while they are produced. The
  full record is in the sub-agent's conversation log.
- Sub-agents work in the same directory. Two at the same time can overwrite each
  other's edits; `[spawn] max_children = 1` makes prompts run one after another.
  Several sub-agents also mean more model calls and MCP connections.
- A cancel ends a command `bash` runs, but what it has changed stays.
- When you leave, the sub-agents end too.

Piped input, `one-shot`, `serve` and agents made with `spawn` work without
sub-agents: the process answers by itself. See
[`doc/usage.md`](doc/usage.md#main-agent-and-sub-agents) for the details.

### Detached agents

`agent-cli spawn` creates a peer without a second terminal. The child runs
headless in its own session and does not depend on the launcher — it survives
the launcher's exit, `Ctrl+C`, and terminal hang-up:

```bash
agent-cli spawn --name worker      # start a detached headless peer
agent-cli list                     # `worker` is registered like any peer
agent-cli ask worker "..."         # talk to it (send / ask / send_to tool)
agent-cli stop worker              # ask it to shut down cleanly
```

The child inherits the launcher's config file (hence the same
`[runtime] registry_dir`), so it is immediately discoverable. Having no console
to answer a y/N prompt, a headless agent auto-approves tool execution. Inside a
REPL the same is available as `/spawn [name] [provider]` and `/stop <peer>`. See
[`doc/usage.md`](doc/usage.md) "Detached agents".

### Groups

A **group** is a shared identifier for agents launched together, so a whole
cohort is recognizable. Assign one with `--group <id>` (or the `[runtime] group`
config key); a detached child inherits its launcher's group automatically, so the
id is named once at the root:

```bash
agent-cli spawn --group team --name lead     # a grouped detached peer
agent-cli spawn --group team --name helper    # inherits nothing to restate — same group
agent-cli list --group team                   # only team members (GROUP column)
agent-cli groups                              # team  2  lead, helper
```

`agent-cli groups` scans the live registry and lists the distinct groups
currently running with their member counts (ungrouped agents fall under a `-`
bucket). A group is fixed at launch. See [`doc/usage.md`](doc/usage.md) "Groups".

### Updating

`agent-cli update` rebuilds an installed agent-cli from the repository. Since
agent-cli ships no prebuilt binaries (install is a source build), the update is
too: it runs `cargo install --git … --branch main` into the running binary's
prefix and verifies the new `--version`. It needs the Rust toolchain (`cargo`)
and is Linux-only.

```bash
agent-cli update --check       # report current vs latest release; change nothing
agent-cli update               # confirm, then rebuild from main
agent-cli update --yes         # skip the confirmation prompt
agent-cli update --ref v0.11.0 # build from a specific tag (or another branch)
```

Without `--ref` the update builds from **`main`** — a bare `agent-cli update` is
exactly `agent-cli update --ref main`.

See [`doc/usage.md`](doc/usage.md) "Updating".

### Setting up aiprj

[aiprj](https://github.com/aquaxis/aiprj) gives a project rules and commands such
as `/setup_ai` and `/ai` for AI-assisted development.

```bash
agent-cli --setup-aiprj            # in the current directory
agent-cli --setup-aiprj=my-project # in another one; the equals sign is required
```

- This downloads the installer of aiprj from its `main` branch and runs it. There
  is no signature check. It needs `curl` and `tar`.
- It replaces `.agent-cli/config.toml` and `.claude/settings.json`. If one of them
  exists, agent-cli asks first.
- **The installed `.agent-cli/config.toml` turns on automatic approval of tool calls
  and the `spawn` tool in that directory.**
- It has no `[provider]`: that comes from your own configuration. If you have none
  yet, create it with `agent-cli setup`.

See [`doc/usage.md`](doc/usage.md) "Setting up aiprj", also for removing it.

### MCP servers

agent-cli can act as a **Model Context Protocol (MCP) client**: declare external
servers under `[[mcp.servers]]`, and on `run` / `serve` their tools are
discovered (in the interactive start by each sub-agent) and offered to the agent as `mcp__<server>__<tool>` (alongside the
built-ins, through the same approval gate). Servers are reached over **stdio** (a
subprocess) or **http** (Streamable HTTP to a URL); only MCP tools are consumed;
Linux-only.

```toml
[[mcp.servers]]                 # stdio
name    = "filesystem"
command = "npx"
args    = ["-y", "@modelcontextprotocol/server-filesystem", "/home/user"]

[[mcp.servers]]                 # http (Streamable HTTP)
name      = "remote"
transport = "http"
url       = "https://example.com/mcp"
```

```bash
agent-cli mcp list   # connect and list each server's tools
```

A server that fails to launch or handshake is logged and skipped, never aborting
startup. See [`doc/config.md`](doc/config.md) "[mcp]" and
[`doc/usage.md`](doc/usage.md) "MCP servers".

### Skipping tool approval

Every tool call, MCP tools included, requests a y/N approval by default. There are three ways to skip approval:

| Method | Example |
|--------|---------|
| Config file | `[runtime] auto_approve_tools = true` |
| CLI flag | `agent-cli run --auto-approve-tools` |
| REPL command | `/auto on` (`/auto off` returns to approval mode, `/auto status` shows the current value) |

In approval mode, each tool request shows `[tool approval] <tool> <args>` and `approve? [y/N]:`; in the interactive start the name of the sub-agent that asks stands before the tool. Only `y` / `yes` is accepted; anything else counts as denial, except that `Enter` on an empty line does nothing in the interactive start. A question opens only after 700 ms without a key, so that it does not catch what you are typing. Control and invisible characters in a request are shown as `\u{…}`.

This governs the tools `agent-cli` runs itself, also when Claude Code or Codex
calls them (`agent_tools`). The own tools of these two programs run inside them,
so none of the three methods apply — use the `permission_mode` / `tools` /
`allowed_tools` / `disallowed_tools` keys of `claude-cli`, and `sandbox` /
`add_dir` / `approval_policy` of `codex-cli` instead.

### Custom slash commands

Every `*.md` file in `.agent-cli/commands/` becomes a slash command named after the file stem, so `.agent-cli/commands/review.md` defines `/review`. Running it expands the file and submits the result to the agent as a user prompt.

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

| Placeholder | Expands to |
|-------------|-----------|
| `$ARGUMENTS` | The whole argument string after the command name |
| `$1`, `$2`, … | The Nth whitespace-separated argument; absent ones become empty |
| `@<path>` | The file's contents (`[error: cannot read @<path>]` if unreadable) |

- Built-in commands take precedence — a custom `help.md` never shadows `/help`.
- A prefix matching exactly one custom command runs it and prints `[auto] /<typed> → /<resolved>`; several matches list the candidates instead.
- `/commands` lists what is loaded, `/reload-commands` re-scans without restarting.
- The directory is `[runtime] commands_dir` (default `.agent-cli/commands`); a missing directory is not an error.

See [`doc/usage.md`](doc/usage.md) "Custom Slash Commands" for the full reference.

### REPL input editing

With a terminal attached, the prompt supports in-place editing and history browsing:

| Key | Action |
|-----|--------|
| `↑` / `↓` | Browse history (the in-progress draft is restored when you come back past the newest entry) |
| `←` / `→` | Move the cursor one character |
| `Ctrl+A` / `Home`, `Ctrl+E` / `End` | Jump to start / end of the line |
| `Backspace` / `Delete` | Delete the character before / at the cursor |
| `Tab` | Complete the slash command being typed |
| `Enter` | Submit the line; the prompt line is free again at once |
| `Esc` | While the log is scrolled, return to the live view; at the approval prompt, deny the tool and cancel the prompt of the sub-agent that asks; while a `!` command runs, stop it; while sub-agents have prompts, drop the waiting ones and cancel the latest running one; otherwise leave history browsing or clear the line |
| `Ctrl+C` | Same as `Esc` at the approval prompt, while a `!` command runs and while sub-agents have prompts; otherwise clear the line, and exit when the line is empty |
| `Ctrl+D` | Exit on an empty line |
| Mouse wheel | Scroll the session log with the prompt line pinned; while scrolled the bottom line reads `Message below` in reverse video (`[ui] mouse_scroll`) |
| Mouse drag | Select a range of the log; releasing copies it to the clipboard (`[ui] mouse_select`). `Shift`-drag selects with the terminal instead |

While the line starts with `/` and has no space, the matching command names are listed on the row **above** the prompt, and `Tab` completes from that list. A line starting with `!` is run in the shell instead of being sent to the model. Raw mode needs a TTY; with piped input the REPL falls back to plain line reading — tools, custom commands, and peer messaging all keep working.

### Suppressing `[thinking]` output

Long-reasoning models such as `glm-5.3-flash:cloud` emit large amounts of thinking text. The interactive start does not show it. With piped input it can fill the output with `[thinking] ...` lines; use `[ui] show_thinking` to control the display volume:

```toml
[ui]
show_thinking = "hidden"     # suppress entirely
# show_thinking = "collapsed"  # default: first 80 chars + "..." on one line
# show_thinking = "expanded"   # full text
```

| Value | Behavior |
|-------|----------|
| `"hidden"` | `[thinking]` is never printed |
| `"collapsed"` (default) | Each thinking delta is truncated to "first 80 chars + `...`"; if multi-line, only the first line is shown |
| `"expanded"` | Full text printed verbatim |

Changes take effect on next `agent-cli` start. See [`doc/config.md`](doc/config.md) "UI Display Mode" for details.

### `[info] max tool-use iterations reached`

This message appears when the AI keeps emitting `tool_use` requests round after round and reaches the per-turn iteration cap without producing a final text answer. It is a guard against runaway loops.

- In the interactive start the prompt is reported as `[failed]` with `max tool-use iterations reached` and what the model had written. With piped input it is an `[info]` line. `one-shot` prints an error on stderr and exits 1.
- The conversation is preserved, so the next prompt can continue the work.
- **Can it be changed via config?** Yes. Edit `[runtime] max_tool_iterations` in `~/.config/agent-cli/config.toml` and restart `agent-cli` (default `24`).
- **Can it be set to "unlimited"?** Strictly no (a true uncapped mode is intentionally not provided to prevent runaway billing / GPU / stdout). The type is `u32`, so the practical maximum is `u32::MAX = 4,294,967,295` — effectively unlimited for any real workflow.
- Recommended ranges: simple chat 4–8, design-then-debug orchestrators 24–48, long-running autonomous experiments 64–256.
- Workarounds: split the prompt, give a more concrete goal, use `denied_tools` in the persona to remove unrelated tools, run `/clear` and retry, or raise `max_tool_iterations`. See [`doc/troubleshooting.md`](doc/troubleshooting.md) and [`doc/config.md`](doc/config.md).

### Termination

Any of the following terminates the process and removes the IPC socket (`<registry_dir>/<agent-id>.sock`) and registry metadata (`<registry_dir>/<agent-id>.json`). It works even mid-stream or while a tool is running. Without work in progress it takes about a second at most; working sub-agents get one second to stop and are then ended, and the prompts they had are lost.

| Method | Action |
|--------|--------|
| REPL command | `/quit` or `/exit` |
| EOF | `Ctrl+D` (stdin close) |
| Signal | `Ctrl+C` (on an empty line with nothing running), `kill <pid>` (SIGTERM), or closing the terminal (SIGHUP, unless it is ignored as under `nohup`) |

## Verification

```bash
# Automated test suite
cargo test

# Format / lint
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings

# Self-diagnostics
agent-cli doctor

# Smoke test (5 stages: provider OK / bash / IPC / subprocess / subprocess AI response)
cargo test --test selftest -- --provider claude
cargo test --test selftest -- --provider ollama

# Semi-automated acceptance scenarios (PASS / SKIP / FAIL aggregated by env-var presence)
scripts/manual_acceptance.sh
```

The smoke test is a program of the source tree, not a command of `agent-cli`: it needs a checkout, and `cargo test` alone does not start it. With an installed `agent-cli` only, use `agent-cli doctor`. Stage 1 requires a live backend and may cost money, as does Stage 5, which needs a working provider plus child-process startup. Stages 2–4 (bash tool, IPC roundtrip, subprocess IPC) run without external dependencies. `--bin <path>` tests an installed program instead of the one just built, `--config <path>` names its configuration.

## Personas

A persona file (Markdown with YAML frontmatter) defines the agent's role, skills, description, allowed / denied tools, model, and temperature. Examples ship under [`example/agents/`](example/agents/).

```bash
mkdir -p ~/.config/agent-cli/agents
cp example/agents/reviewer.md ~/.config/agent-cli/agents/alice.md
agent-cli run --name alice
# → <agents_dir>/alice.md is auto-loaded
```

Resolution order: **`--persona <path>` → `[runtime] persona_file` → `<agents_dir>/<name>.md` → `.agent-cli/persona.md` → built-in default.**

A project can state the role of the agent that runs in it: drop a persona file at `.agent-cli/persona.md` and every agent-cli started in that directory — interactive, headless, or a detached child — adopts it, instead of the built-in default. It is discovered, not requested: absent is not an error, while a file that exists and cannot be loaded is one, naming the path. The file in use is reported at startup and shown by `/persona`.

Minimal example:

```markdown
---
name: alice
role: code reviewer
skills: [Rust, security]
allowed_tools: [bash, read]
denied_tools:  [write]
---

You are a senior reviewer. Always propose minimal-diff fixes.
```

Full frontmatter reference, validation rules, and operational scenarios are in [`doc/personas.md`](doc/personas.md).

## Documentation

- [`doc/usage.md`](doc/usage.md) — CLI and REPL command reference
- [`doc/config.md`](doc/config.md) — full configuration reference (most detailed)
- [`doc/personas.md`](doc/personas.md) — persona reference (all frontmatter keys, operational scenarios)
- [`doc/tools.md`](doc/tools.md) — built-in tool specifications
- [`doc/architecture.md`](doc/architecture.md) — architecture overview
- [`doc/troubleshooting.md`](doc/troubleshooting.md) — known failures and fixes
- [`doc/providers/claude.md`](doc/providers/claude.md) / [`claude-cli.md`](doc/providers/claude-cli.md) / [`codex.md`](doc/providers/codex.md) / [`codex-cli.md`](doc/providers/codex-cli.md) / [`strata.md`](doc/providers/strata.md) / [`maya.md`](doc/providers/maya.md) / [`coralbricks.md`](doc/providers/coralbricks.md) / [`ollama.md`](doc/providers/ollama.md) / [`opencode.md`](doc/providers/opencode.md) / [`llamacpp.md`](doc/providers/llamacpp.md) — per-backend guides
- [`CONTRIBUTING.md`](CONTRIBUTING.md) — development guide
- [`CHANGELOG.md`](CHANGELOG.md) — release notes

## License

MIT License. See [`LICENSE.md`](LICENSE.md).
