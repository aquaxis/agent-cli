# Configuration Reference (`config.md`)

This document provides a comprehensive guide to configuring `agent-cli`. For a quick reference, see `README.md`; for detailed startup options, see `doc/usage.md`.

## Table of Contents

1. [Configuration File Location and Resolution Order](#1-configuration-file-location-and-resolution-order)
2. [Overall Structure and Section Roles](#2-overall-structure-and-section-roles)
3. [Full Item Reference](#3-full-item-reference)
4. [Complete Examples](#4-complete-examples)
5. [API Key and Secret Management](#5-api-key-and-secret-management)
6. [Multiple Profile Usage](#6-multiple-profile-usage)
7. [Bash Tool Tuning](#7-bash-tool-tuning)
8. [UI Display Mode](#8-ui-display-mode)
9. [Common Configuration Mistakes and Diagnostics](#9-common-configuration-mistakes-and-diagnostics)
10. [Applying Configuration Changes and Restarting](#10-applying-configuration-changes-and-restarting)
11. [Context-efficiency Features (opt-in)](#11-context-efficiency-features-opt-in)
12. [Permissions: allow and deny rules](#12-permissions-allow-and-deny-rules)

## 1. Configuration File Location and Resolution Order

Configuration is **layered**. Two files are read and merged, the lower one
providing the base and the upper one overriding it key by key:

```text
1. ~/.config/agent-cli/config.toml <- Base: what holds everywhere
2. ./.agent-cli/config.toml        <- Overlay: what holds in this tree (wins)
```

`--config <path>` (or the environment variable `AGENT_CLI_CONFIG`) **replaces
the chain entirely**. One occurrence means that file alone, which is how an
isolated run is obtained. The flag is **repeatable**, and several occurrences
layer left to right:

```bash
agent-cli --config ./base.toml --config ./project-a.toml run
```

Behavior:

- A project-local file **overlays** the user-level one. Setting `[provider] kind`
  in `.agent-cli/config.toml` no longer discards your `[ui]`, `[runtime]` or
  `[provider.claude]` settings — only the keys the project file actually names
  are replaced.
- Only the **current working directory** is checked for `.agent-cli/config.toml`;
  parent directories are not walked. The path is resolved to an absolute one, so
  a detached agent spawned from here reads the same file.
- If **any** file named by `--config` or `AGENT_CLI_CONFIG` **does not exist**,
  the process exits with an error. No auto-generation is performed.
- `~/.config/agent-cli/config.toml` is **auto-generated** with default values
  only when **no** configuration file exists at all. A project-local file does
  not cause a user-level one to be created.
- `agent-cli setup` creates that file with the same default values whenever it is
  missing, also beside a project-local one. It never changes an existing file, and
  `--config` and `AGENT_CLI_CONFIG` do not change the path.
- The generated file selects `claude-cli`, which needs the installed and logged-in
  Claude Code. Claude Code runs its own tools, without the approval and the
  `[permissions]` of agent-cli.
- A **detached agent inherits the whole chain**, not just the top layer, so it
  runs under the same configuration — and the same `[permissions]` rules — as
  the agent that spawned it.
- The resolved chain can be confirmed with `agent-cli config path`, which prints
  one line per layer, lowest priority first.
- `config.toml` is not the only project-local file `.agent-cli/` carries:
  `.agent-cli/persona.md` states the **role** of the agent that runs in this
  directory (see [`doc/personas.md`](personas.md) §2.4), and
  `.agent-cli/commands/` holds custom slash commands (`[runtime] commands_dir`).
  All three are looked up in the current working directory only.

```bash
agent-cli config path
# /home/alice/.config/agent-cli/config.toml
# /home/alice/work/project-a/.agent-cli/config.toml
```

### How two layers combine

| Value | Behaviour |
|---|---|
| Table (`[provider]`, `[provider.claude]`, …) | **Merged recursively.** Keys the overlay does not mention are kept |
| Scalar (string, number, boolean) | **Replaced** by the overlay |
| Array | **Replaced** by the overlay. `[tools] enabled = ["read"]` in a project file means "this tool set, here" — appending would make it impossible to *narrow* a tool set locally |
| `permissions.deny`, `permissions.allow` | **Unioned.** This is the one exception to the array rule |
| Legacy spellings (`tools.shell`, `permissions.defaultMode`) | **Normalized** to the canonical spellings per layer, **before** the merge, and the rename is reported. The last layer mentioning the key wins whatever spelling it used. A layer carrying **both** spellings of one key combines them — the canonical spelling wins each conflict, the legacy table's keys fill where the canonical one is absent — instead of failing with `duplicate field …` |

`permissions.deny` unions rather than replacing because otherwise a project file
could delete a machine-wide deny rule simply by redefining the list — and a
project directory is exactly the thing you may not have written yourself. See
[§12](#12-permissions-allow-and-deny-rules). `permissions.allow` unions for
symmetry; since an allow can never beat a deny, a wider allow list cannot widen
the boundary either way.

Use `agent-cli doctor` when a value surprises you: it prints every layer in
order, marking any that is absent. A surprising value is usually a value from a
layer you forgot you had.

A fully commented starting point covering every section below ships with the
repository as [`example/config.example.toml`](../example/config.example.toml).
Copy it to the resolved path and edit, or point `--config` at your own copy.
Like the generated file, it selects `claude-cli`, which needs the installed
Claude Code. Unlike that file, it switches on `auto_approve_tools` and the `spawn` tool: tools then
run without a question. The sections of the other backends are filled in, except for
`[provider.codex]`; to use one of them, change `kind`.

## 2. Overall Structure and Section Roles

```toml
[provider]                  # Which backend to use
[provider.claude]           # claude backend-specific settings
[provider.claude-cli]      # claude-cli backend (drives the local `claude` CLI)
[provider.codex]            # codex (OpenAI) backend-specific settings
[provider.codex-cli]       # codex-cli backend (drives the local `codex` CLI)
[provider.strata]           # strata backend (local engine, no key)
[provider.maya]             # maya backend (local engine Project Maya, no key)
[provider.coralbricks]      # coralbricks backend (hosted service, needs a key)
[provider.ollama]           # ollama backend-specific settings
[provider.opencode]         # opencode backend (local serve / OpenCode Zen)
[provider."llama.cpp"]      # llama.cpp server-specific settings (key must be quoted)
[provider.<name>]           # a provider of your own (a section with the key `api`)

[runtime]                   # Runtime behavior and paths
[tools]                     # Tool-wide settings
[tools.bash]                # Bash tool tuning
[tools.websearch]           # websearch tool endpoint / key (opt-in)

[ui]                        # Display mode
[permissions]               # Per-call allow / deny rules for tool calls
[shell]                     # `!<command>` typed at the prompt
[spawn]                     # limits on agents the `spawn` tool may create
[history]                   # Opt-in history-window management
[mcp]                       # MCP client: global options
[[mcp.servers]]             # MCP client: one external server per entry
```

## 3. Full Item Reference

### `[provider]`

| Key | Type | Default | Required | Description |
|------|----|------|------|------|
| `kind` | string | none; the generated file has `"claude-cli"` | Yes | Backend to use: `"claude"` / `"claude-cli"` / `"codex"` / `"codex-cli"` / `"strata"` / `"maya"` / `"coralbricks"` / `"ollama"` / `"opencode"` / `"opencode-go"` / `"llama.cpp"`, or the name of a configured provider (a `[provider.<name>]` section below, with the key `api`) |

### `[provider.claude]` / `[provider.codex]` / `[provider.strata]` / `[provider.maya]` / `[provider.coralbricks]` / `[provider.ollama]` / `[provider.opencode]` / `[provider."llama.cpp"]`

| Key | Type | Default | Required | Description |
|------|----|------|------|------|
| `model` | string | Per-backend default | No | Model name to use |
| `api_key_env` | string | Per-backend default | Cond. | Environment variable name holding the API key (not the value itself). For `opencode`, presence selects cloud (Zen) vs local mode. For `codex`, `strata`, `maya`, `coralbricks` and `llama.cpp`, a variable that is named here but not set or empty stops the start; without a key, leave `api_key_env` out (not possible with `coralbricks`) |
| `base_url` | string | Per-backend default | Cond. | Endpoint URL. Override when using a proxy or compatible server |
| `thinking` | bool | `true` (only meaningful for claude) | Cond. | Ask for thinking (`claude` only), in the form the model takes. `false` switches it off where the model allows that; a warning in the log output names a Claude model that may think all the same. See [`doc/providers/claude.md`](providers/claude.md#thinking-and-temperature) |
| `max_tokens` | int | `32000` (`4096` for Claude models before 3.7); `llama.cpp`: the server's default | No | Most output tokens of one answer, thinking included. Used by `claude`, `opencode` with `api = "anthropic"`, and `llama.cpp` — the last also as a [provider of your own](#a-provider-of-your-own-configured-providers) with `api = "openai"` forwards it. Must not exceed the model's maximum. An answer cut off by it is reported, and the prompt counts as failed unless complete tool calls came with it |
| `prompt_cache` | bool | `false` (**claude only**) | No | Opt-in Anthropic prompt caching (`cache_control` on system / tools / conversation tail). See §11 |
| `persistent_session` | bool | `false` (**opencode local only**) | No | Opt-in: reuse one OpenCode server session across turns. See §11 |
| `api` | string | `"openai"` (**opencode cloud only**) | No | Cloud wire format: `"openai"` → `{base}/chat/completions`; `"anthropic"` → `{base}/messages`. Pair with the matching `base_url` (e.g. `https://opencode.ai/zen/go/v1`) |
| `session_id` | string | generated per process (**opencode cloud only**) | No | The `x-opencode-session` id sent with every cloud request. OpenCode Go rejects requests without one; agent-cli generates a stable `ses_<ulid>` per agent, so set this only to pin one id across restarts |
| `request_timeout_secs` | int | `900` | No | Total HTTP timeout incl. streaming |
| `temperature` | float | Backend default | No | Sampling temperature. When omitted, the field is left out of the request entirely and the backend's own default applies. A persona's `temperature` overrides this for the agent that loads it. With `claude` it is not sent where the model refuses it: Claude 4.7 and later, and Claude 3.7 to 4.6 while they are asked for thinking; a warning in the log output says so. The same holds for `opencode` with `api = "anthropic"` in cloud mode, for Claude 4.7 and later |
| `max_retries` | int | `3` (**ollama only**) | No | Retry count for transient failures (retryable HTTP status, timeout, connection error). Other backends do not retry |

#### `llama.cpp` sampling keys

These keys are read from any `[provider.*]` table, but they are sent only by
`llama.cpp` and — on the same wire and by the same provider — by a
[provider of your own](#a-provider-of-your-own-configured-providers) with
`api = "openai"`. Written in the section of another built-in kind, as
`[provider.codex]`, they have no effect. `max_tokens` is the exception (see
above): `claude` and `opencode` on the `anthropic` wire use it too. The keys mirror the `llama-cli`
flags of the same name.
All are optional — omit a key and the server's own default applies.

| Key | Type | `llama-cli` equivalent | Description |
|------|----|------|------|
| `max_tokens` | int | `-n` / `--n-predict` | Maximum number of tokens to generate |
| `top_k` | int | `--top-k` | Top-K sampling cutoff |
| `top_p` | float | `--top-p` | Nucleus sampling cutoff |
| `min_p` | float | `--min-p` | Minimum-probability cutoff |
| `repeat_penalty` | float | `--repeat-penalty` | Repetition penalty |
| `repeat_last_n` | int | `--repeat-last-n` | Window size the repetition penalty applies to |
| `seed` | int | `--seed` | Sampling seed for reproducible output |

Per-backend defaults:

| kind | model default | base_url default | api_key_env default |
|------|-----------|---------------|-------------------|
| claude | `claude-opus-4-7` | `https://api.anthropic.com` | `ANTHROPIC_API_KEY` |
| codex | `gpt-4.1` | `https://api.openai.com/v1` | `OPENAI_API_KEY` (omitting `api_key_env` is now keyless: no header is sent) |
| strata | `strata` | `http://127.0.0.1:8080/v1` | (none — keyless by default) |
| maya | `maya` | `http://127.0.0.1:8080/v1` | (none — keyless by default) |
| coralbricks | `coralbricks/glm-5.4-value` | `https://inference.coralbricks.ai/v1` | `CORALBRICKS_API_KEY` (has to be set) |
| ollama | `glm-5.1:cloud` | `http://127.0.0.1:11434` | (not needed) |
| opencode | `claude-sonnet-4-5` | `http://127.0.0.1:4096` (local) / `https://opencode.ai/zen/v1` (when key set) | (none = local; set = cloud, e.g. `OPENCODE_API_KEY`) |
| opencode-go | `qwen3.8-max` (also defaults `api = "openai"`) | `https://opencode.ai/zen/go/v1` | `OPENCODE_API_KEY` |
| llama.cpp | `default` | `http://127.0.0.1:8080` | (optional) |
| `[provider.<name>]` section | (none: you write the model and the URL) | (none: you write the URL) | yours, `api_key_env`, optional on `"openai"`, required on `"anthropic"` |

`strata`, `maya`, `coralbricks` and `llama.cpp` are served by the same
mechanism as a [`[provider.<name>]` section of your own](#a-provider-of-your-own-configured-providers):
their kind name and their section are read as one configuration, with the
defaults of the table above (one table in the program, `BUILT_IN_DEFAULTS`)
laid over whatever the section leaves unset. `kind = "<kind>"` therefore
selects a provider the same way a section does, and each keeps its kind name
everywhere it is displayed. The defaults themselves, and the errors, are the
ones described above and in the per-backend guides.

### A provider of your own: configured providers

A configured provider is a section named `[provider.<name>]` below `[provider]`.
The section, with the four kinds whose defaults a table of the program serves,
is one construction: what is said here of a section of your own holds for those
kinds' sections too, except where a default of their table stands behind a key
they leave unset.

A section below `[provider]` whose name is none of the eleven kinds above and
which carries the key `api` is a **configured provider**: a backend described
entirely by its section, built and displayed — startup banner, `agent-cli
providers`, errors — under the name you picked. It is selected the same way a
built-in kind is: `kind = "<name>"` or `--provider <name>` for the process, the
`provider` argument of the `spawn` tool for an agent of its own; `--model` and a
persona's `model` / `temperature` reach its section as they reach the section of
a built-in kind. Besides the four keys below, `temperature` (of the section,
or from a persona), `request_timeout_secs` and the
[sampling keys below](#llamacpp-sampling-keys) have an effect — on the
`api = "openai"` wire all of them, on the `api = "anthropic"` one `max_tokens`
as `claude` takes it; every other key in the section is carried and ignored.

| Key | Type | Default | Required | Description |
|------|----|------|------|------|
| `model` | string | none | Yes | Model name to use |
| `base_url` | string | none | Yes | Endpoint URL |
| `api` | string | none | Yes | Wire format: `"openai"` (Chat Completions, `Authorization: Bearer <key>`) or `"anthropic"` (Messages, `x-api-key`). No other value is accepted |
| `api_key_env` | string | unset | No | Environment variable holding the key (not its value). On the `"openai"` wire it may be left out: without it no key header is sent. On the `"anthropic"` wire a key is needed: without `api_key_env` the start fails with an error naming the section, and a variable that is unset or blank fails the start with an error naming the variable |

A section of one of the four kinds served by the same table
(`[provider.strata]`, `[provider.maya]`, `[provider.coralbricks]`,
`[provider."llama.cpp"]`) is different: its name is a built-in kind, and the
defaults of the table stand behind what the section leaves unset, so `model`
and `base_url` are not needed there. A section of your own with any other name
has no defaults at all: `model` and `base_url`
must be written out. Each missing one stops the start with an error naming the
section and the key — `[provider.acme] missing key "model"` — and `api` given
any other word than the two above names the word:
`[provider.acme] api "grpc" is not "openai" or "anthropic"`.
(One of the four kinds accepts `api` too, but only with the word its kind
speaks — all four speak `"openai"`.)

The rule that makes such a section a provider is the key `api` alone: a section
below `[provider]` whose name is not a built-in kind and which **does not** carry
`api` is kept as it always was and has no effect. Selecting its name still fails
with today's unknown-kind message, which names the missing section and says what
a section of one's own needs:

```
unknown provider kind; a section [provider.<name>] below [provider] with the key
"api" would name a provider of your own
```

A built-in kind keeps its own section and its own defaults whatever the keys in
it are — the key `api` in one stays the one the kind already reads, the cloud
wire of `opencode`. `agent-cli providers` lists configured providers after the
built-in kinds, with model and key status, and `agent-cli doctor` counts the kind
as known, so a broken section is reported there with its error. One faulty
configured section does not stop the others: a sound one beside it builds and
runs, and the broken one is told with its error only when its name is asked for.
Both the generated configuration and
[`example/config.example.toml`](../example/config.example.toml) carry one
switched-off commented block showing the form, `[provider.example]`; remove the
`#` from its lines to use one.

```toml
[provider]
kind = "acme"          # or: agent-cli --provider acme

[provider.acme]
model       = "some-model"
base_url    = "https://example.invalid/v1"
api         = "openai"      # "openai" = Chat Completions, "anthropic" = Messages
api_key_env = "ACME_API_KEY"  # optional on "openai", needed on "anthropic"
```

### `[provider.claude-cli]`

Drives the locally installed **Claude Code CLI** (`claude`) as a backend. It
takes no `api_key_env`, `base_url`, or `request_timeout_secs`: authentication
and endpoints belong to Claude Code itself. Every key below is optional, and the
whole section may be omitted. See
[`doc/providers/claude-cli.md`](providers/claude-cli.md).

| Key | Type | Default | Description |
|------|----|------|------|
| `bin` | string | `"claude"` | Executable. A value containing a path separator is used as-is; otherwise it is resolved on `PATH`. A missing binary is a startup error |
| `model` | string | (Claude Code's own) | `--model` |
| `mode` | string | `"delegation"` | `"delegation"` — Claude Code runs its own tools and keeps its session; `"gateway"` — a chat endpoint without tools (`--tools "" --strict-mcp-config`), except those named in `agent_tools` |
| `transport` | string | `"stream"` | `"stream"` — token deltas; `"oneshot"` — the last result as a whole at the end of the turn. Both exchange JSON with Claude Code (`stream-json` in both directions), with the prompt on stdin |
| `session` | string | `"persistent"` | Delegation only. `"persistent"` reuses one Claude Code session and sends only new messages; `"ephemeral"` adds `--no-session-persistence` and re-sends the transcript |
| `tools` | array | unset | `--tools`. `[]` means no tools: `--strict-mcp-config` is added and keeps out the MCP servers of your Claude account and settings. Ignored in gateway mode, where Claude Code never has tools of its own |
| `allowed_tools` | array | unset | `--allowed-tools` |
| `disallowed_tools` | array | unset | `--disallowed-tools` |
| `agent_tools` | array | `["send_to", "list_agents", "stop_agent"]` in the interactive start, otherwise none; none with `mode = "gateway"` or `tools = []` | Tools of agent-cli that Claude Code may call: tool names, `"mcp"` for all tools of the `[mcp]` servers, `"all"` for every tool, `[]` for none. See [below](#agent_tools) |
| `permission_mode` | string | unset | `--permission-mode`, passed through unvalidated |
| `turn_timeout_secs` | int | `900` | Per-turn wall clock. On expiry the child is killed and the turn ends with an error; the provider stays usable |
| `max_budget_usd` | float | unset | `--max-budget-usd`. Recommended for unattended use |
| `system_prompt_mode` | string | `"append"` | `"append"` → `--append-system-prompt`; `"replace"` → `--system-prompt` |
| `extra_args` | array | `[]` | Extra CLI flags appended verbatim. An `--mcp-config` written here also counts in gateway mode and with `tools = []`. The server name `agent-cli` is reserved while tools of agent-cli may be offered |

Unknown values for `mode`, `transport`, `session`, or `system_prompt_mode` are
rejected at startup with the accepted set listed.

Two consequences worth knowing before choosing a mode:

- **Gateway mode runs without tools unless you name some.** Claude Code has
  neither its built-in tools nor the MCP tools of your Claude account or settings
  there, and the model will describe the tool it would use and stop. With
  `agent_tools = ["all"]` it uses the tools of agent-cli, and only those.
- **Claude Code's own tools bypass agent-cli's approval prompt.** Claude Code has
  already run such a tool by the time it reports it, so those events are never
  turned into agent-cli tool calls (that would execute everything twice).
  Control permissions with `permission_mode` / `tools` / `allowed_tools` /
  `disallowed_tools`. The tools named in `agent_tools` do go through
  `[permissions]` and approval.

### `[provider.codex-cli]`

Drives the locally installed **Codex CLI** as a backend — the codex sibling of
`[provider.claude-cli]`. By default it keeps one `codex app-server` child running
and exchanges JSON with it in both directions (JSON-RPC over stdio). Codex marks
its app-server as experimental; `transport = "items"` is the way back to one
`codex exec` per turn. It takes no `api_key_env`,
`base_url`, or `request_timeout_secs`: authentication belongs to Codex itself
(e.g. a ChatGPT login). Every key below is optional, and the whole section may
be omitted. See [`doc/providers/codex-cli.md`](providers/codex-cli.md).

| Key | Type | Default | Description |
|------|----|------|------|
| `bin` | string | `"codex"` | Executable. A value containing a path separator is used as-is; otherwise it is resolved on `PATH`. A missing binary is a startup error |
| `model` | string | (Codex's own) | The model |
| `transport` | string | `"app-server"` | `"app-server"` — one resident child, JSON-RPC in both directions, token deltas; `"items"` — one `codex exec --json` per turn, the prompt goes in as text, every message arrives as a whole; `"oneshot"` — the same, but only the last message is delivered, at the end |
| `app_server` | bool | unset | Older spelling. `true` means `transport = "app-server"` and is an error next to another transport; `false`, written out without a `transport`, means `"items"` |
| `session` | string | `"persistent"` | `"persistent"` — resumes the Codex thread, except with `"oneshot"`, which re-sends the conversation every turn; `"ephemeral"` — a fresh thread each turn that Codex does not keep |
| `sandbox` | string | `"workspace-write"` | Codex's own default is read-only, which would block every delegated tool, so the backend default is `workspace-write`; `read-only` / `workspace-write` / `danger-full-access` |
| `add_dir` | array | `[]` | Additional directories Codex may write to |
| `agent_tools` | array | `["send_to", "list_agents", "stop_agent"]` in the interactive start, otherwise none; none with `"items"` and `"oneshot"` | Tools of agent-cli that Codex may call, written as for `claude-cli`. They run outside Codex's sandbox. A list that is not empty is an error with `"items"` and `"oneshot"`. See [below](#agent_tools) |
| `approval_policy` | string | unset (`never`) | When Codex asks for approval. Nobody can answer, so over the app-server every request is refused and shown in the output. `on-failure` is sent to the app-server as `on-request` |
| `bypass_sandbox_and_approvals` | bool | `false` | No sandbox and no approvals (overrides `sandbox` and `approval_policy`; unattended use at your own risk) |
| `skip_git_repo_check` | bool | `true` | Lets Codex run outside a trusted git directory; `false` honours Codex's own trust gate. Only `codex exec` has that gate, so `false` needs `"items"` or `"oneshot"` |
| `turn_timeout_secs` | int | `900` | Limit for the whole turn, whatever the transport; output does not extend it. On expiry the child is ended and the next turn starts a fresh thread |
| `extra_args` | array | `[]` | Extra CLI flags appended verbatim. The app-server takes `-c`/`--config`, `--enable`, `--disable` and `--strict-config` only; anything else needs `"items"` or `"oneshot"` |

Unknown values for `transport` or `session` are rejected at startup with the
accepted set listed. A setting the app-server has no counterpart for
(`skip_git_repo_check = false`, other `extra_args`) selects `items` when neither
`transport` nor `app_server` is written, with a warning at startup that names it.
With the app-server written out it is an error. How each setting reaches Codex is
listed in [`doc/providers/codex-cli.md`](providers/codex-cli.md#how-the-settings-reach-codex).

Two consequences worth knowing before choosing this backend:

- **Delegation only.** Codex always has its own tools (there is no gateway mode,
  because the `--tools ""` that claude-cli has does not exist). They arrive
  already executed inside Codex's sandbox and are not run again, so agent-cli's
  approval prompt is not involved. Only the tools named in `agent_tools` go
  through `[permissions]` and approval.
- **A running shell command can stay behind.** A command that Codex is running
  may outlive a cancel or the end of agent-cli, because it is a process of Codex.

#### `agent_tools`

The same key in `[provider.claude-cli]` and `[provider.codex-cli]`. It names the
tools of agent-cli that the program may call:

```toml
[provider.codex-cli]
agent_tools = ["send_to", "list_agents", "stop_agent", "mcp"]
```

- Without the key, `send_to`, `list_agents` and `stop_agent` are offered in the
  interactive start on a terminal only. `run` with piped input, `one-shot`,
  `serve` and detached agents offer nothing unless the key is written: a piped
  script would lose its next line as the answer to a question, and the others
  would run the calls without one. A written list applies everywhere.
- It only narrows. `[tools] enabled`, the persona's lists and `[mcp]` decide which
  tools there are.
- The calls run in agent-cli, under [`[permissions]`](#12-permissions-allow-and-deny-rules)
  and its approval. `turn_timeout_secs` stands still while a question is open or
  the tool runs.
- As with other arrays, the list of a later configuration layer replaces the
  earlier one as a whole.
- `agent_tools = []` is the way back: it offers nothing, and the parts of Claude
  Code and Codex this rests on are not used. One of them is marked experimental,
  the other is not fully documented.

What is offered by default, who answers the questions and what to consider before
naming more tools: [`doc/tools.md`](tools.md#tools-of-agent-cli-in-claude-code-and-codex).

`opencode` runs in two modes selected by **API-key presence**: no resolved key → **local** mode against a running `opencode serve` (native session API); key resolved → **cloud** mode against OpenCode Zen (OpenAI-compatible). `opencode-go` is a convenience alias that fills in `base_url` with the Go endpoint, `api` with `"openai"`, `model` with one the Go endpoint serves, and `api_key_env` with `"OPENCODE_API_KEY"`, wherever `[provider.opencode]` leaves them unset or still has the local values of the generated file (`http://127.0.0.1:4096`, `claude-sonnet-4-5`). See [`doc/providers/opencode.md`](providers/opencode.md).

`strata` runs the same OpenAI Chat Completions wire as `codex` against the **Strata** local engine with no key: `kind = "strata"` keeps its kind — sessions, the startup banner, the registry and provider errors all display **`strata`** — and builds from `[provider.strata]` with `base_url` `http://127.0.0.1:8080/v1` and `model` `strata` prefilled; `api_key_env` stays unset, so no `Authorization` header is sent (keyless). A `[provider.strata]` table, if present, overrides field by field; the defaults of the table fill only the fields it leaves unset, and a `[provider.codex]` table in the same file is never consulted. Strata binds to loopback by default, and the server must be running before the session starts — a down engine surfaces as a connection error on the first request. See [`doc/providers/strata.md`](providers/strata.md).

`maya` and `coralbricks` use the same wire. Each reads only its own section, fills the keys that are unset with the defaults above, and is displayed under its own name.

- `maya` is the local engine **Project Maya**. Without `api_key_env` no `Authorization` header is sent. Its port is that of Strata, so to run both, give one of them another port and `base_url`. See [`doc/providers/maya.md`](providers/maya.md).
- `coralbricks` is a **hosted service**: prompts go to a third party and are billed. If the variable named by `api_key_env` is not set or empty, the backend does not start. The documents of the service call the variable `CORAL_API_KEY`; if you have that one, set `api_key_env = "CORAL_API_KEY"`. See [`doc/providers/coralbricks.md`](providers/coralbricks.md).

### `[runtime]`

| Key | Type | Default | Description |
|------|----|------|------|
| `auto_approve_tools` | bool | `false` | When `true`, skips the y/N approval prompt for tool execution. At runtime, the same toggle can be switched via REPL commands `/auto on` / `/auto off` / `/auto status`. In the interactive start the setting of the main agent decides for all its sub-agents |
| `log_dir` | string | `~/.local/share/agent-cli/logs` | Directory where conversation logs are saved |
| `registry_dir` | string | empty | Location of the agent registry. When empty, uses `$XDG_RUNTIME_DIR/agent-cli` or `/tmp/agent-cli` |
| `agents_dir` | string | `~/.config/agent-cli/agents` | Directory to search for persona files (`<agents_dir>/<name>.md`). See [`doc/personas.md`](personas.md) for details |
| `persona_file` | string | empty | Explicit persona file path. When empty, falls back to `<agents_dir>/<name>.md`, then the project-local `.agent-cli/persona.md`, then the built-in default. Being explicit, a value here **outranks the project-local persona** — a user-level setting hides every project's own role. See [`doc/personas.md`](personas.md) for details |
| `max_tool_iterations` | u32 | `24` | Upper limit for tool_use iterations within a single turn. Minimum is 1 (`0` counts as `1`; a negative value is an error at startup), maximum is `u32::MAX = 4,294,967,295`. This is a safeguard to prevent infinite loops. See "Tuning `max_tool_iterations`" below for details |
| `commands_dir` | string | `.agent-cli/commands` | Directory scanned for user-defined custom slash commands (`*.md`). Relative paths resolve against the working directory; `~` and env-style paths are expanded. An empty string falls back to the default, and a directory that does not exist is not an error — the REPL simply runs with built-in commands only. See [`doc/usage.md`](usage.md) "Custom Slash Commands" |
| `group` | string | unset | Default group id for agents this config launches. The `--group` command-line flag overrides it; with neither, agents are ungrouped. Detached children inherit their launcher's effective group. See [`doc/usage.md`](usage.md) "Groups" |

#### Tuning `max_tool_iterations`

This is the upper limit for the loop where the AI repeats `tool_use -> tool result -> tool_use -> ...` for a single user input. When the limit is reached, the turn ends. The interactive start reports the prompt as `[failed]` with `max tool-use iterations reached` and what the model had written; with piped input the line is `[info] max tool-use iterations reached`.

**Q&A:**

| Question | Answer |
|------|------|
| Can I change this in the config file? | Yes. Edit `[runtime] max_tool_iterations` and restart `agent-cli`. It cannot be changed dynamically in a running REPL. |
| Is an unlimited setting possible? | Not strictly. The type is `u32`, so the maximum is `u32::MAX = 4,294,967,295` iterations (practically unlimited). A "truly unlimited loop" is intentionally not provided to prevent runaway API costs, GPU occupation, and stdout blocking. If you need effectively unlimited, set `max_tool_iterations = 4294967295`. |

**Boundary value behavior:**

- `0`: Treated as `1` iteration via `.max(1)` in the implementation.
- `1` to `u32::MAX`: Used as-is.
- Negative values and values exceeding `u32::MAX`: Cause an error during TOML parsing, and startup fails.

**Recommended ranges (by use case):**

| Use case | Recommended value | Rationale |
|------|--------|------|
| Simple conversation / education | `4-8` | Truncates runaway loops earlier |
| Default (design-then-debug, etc.) | `24` (default) | Fits a typical workflow of design artifact generation -> verification -> lint fix -> write |
| Multi-step orchestrator | `32-48` | When calling multiple tools sequentially |
| Long autonomous execution (experimental) | `64-256` | When decomposing large tasks step by step |
| Beyond that | Not recommended | You should suspect the AI is stuck in a loop. Operate with the assumption that you can intervene: `Esc` (or `Ctrl+C`, or `/cancel`) cancels the prompt |

Configuration example:

```toml
[runtime]
max_tool_iterations = 48   # Multi-step orchestrator use case
```

### `[tools]`

| Key | Type | Default | Description |
|------|----|------|------|
| `enabled` | string[] | `["bash","read","write","send_to","list_agents","stop_agent","monitor","edit","glob","grep","websearch","webfetch"]` | Tools to enable |

If the persona has `allowed_tools` / `denied_tools`, the **intersection / difference** with this list determines the final tool set. With `claude-cli` and `codex-cli` only the tools of this set that [`agent_tools`](#agent_tools) names are offered.

**`spawn` is opt-in**, and the interactive start never offers it: its sub-agents create no agents of their own. It is the one built-in absent from the default list: it creates detached agent-cli peers, and creating processes is more impactful than the rest. Add `"spawn"` to `enabled` to offer it; `[spawn]` below then bounds how many and how deep. `list_agents` and `stop_agent` are enabled by default — listing is read-only and stopping cannot reach outside the agent's own tree — so an agent that can create peers can also see and stop them. See [`doc/tools.md`](tools.md).

**Legacy tool names.** The pre-rename names `shell`, `fs_read`, and `fs_write`
are still accepted in `enabled` (and in persona `allowed_tools` / `denied_tools`)
and are mapped to `bash`, `read`, and `write` respectively, so configuration
files written before the rename keep working. New configurations should use the
canonical names.

### `[tools.bash]`

| Key | Type | Default | Description |
|------|----|------|------|
| `timeout_ms` | int | `120000` | Timeout per command, **in milliseconds** (the default is 120 seconds) |
| `max_output_kb` | int | `256` | Maximum retained size for stdout/stderr (KB) |

A legacy `[tools.shell]` table is still loaded as `[tools.bash]`, so an old
configuration file does not break. Its `timeout_secs` key has no equivalent and
is ignored — the default `timeout_ms` applies unless you add it explicitly.

### `[tools.websearch]`

Configuration for the `websearch` tool. Network access is opt-in: while
`api_key_env` and `endpoint` are unset, `websearch` returns a configuration hint
instead of results, and every other tool is unaffected.

| Key | Type | Default | Description |
|------|----|------|------|
| `api_key_env` | string | unset | Name of the environment variable holding the search API key (not the key itself) |
| `endpoint` | string | unset | Search endpoint URL (provider-specific) |
| `provider` | string | `"tavily"` | Search provider identifier. `"tavily"` is the only supported provider; any other value is rejected |

```toml
[tools.websearch]
api_key_env = "TAVILY_API_KEY"
endpoint    = "https://api.tavily.com/search"
provider    = "tavily"
```

### `[ui]`

| Key | Type | Default | Description |
|------|----|------|------|
| `show_thinking` | string | `"collapsed"` | Thinking display mode: `"collapsed"` (truncated to the first 80 characters + first line) / `"expanded"` (full text) / `"hidden"` (not displayed). **No effect in the interactive start**, which shows no thinking. See "UI Display Mode" below for details |
| `show_progress` | bool | `true` | Draw a progress indicator (activity line + spinner and elapsed time) while a turn runs. **No effect in the interactive start**, which shows a row for each working sub-agent instead, nor with piped input; see "UI Display Mode" below |
| `show_tool_results` | bool | `true` | Print the `[tool-call]` and `[tool-result]` lines at all. `false` suppresses both lines entirely (they are hidden together, as one choice — not independently), whatever the progress indicator is doing; the model and the conversation log still receive every call and result in full. In the interactive start it governs the one line printed for a tool call that runs without a question; results are never printed there; see "UI Display Mode" below |
| `color` | string | `"auto"` | Colour the output: `"auto"` (colour a stream only when it is an interactive terminal and `NO_COLOR` is unset), `"always"`, `"never"`. See "UI Display Mode" below |
| `mouse_scroll` | bool | `true` | Scroll the session log with the mouse wheel, keeping the prompt line pinned. Only active when stdin and stderr are both terminals; see "UI Display Mode" below |
| `scrollback_lines` | integer | `2000` | Lines of session output kept for scrolling back. `0` keeps none, which also disables the wheel scrollback |
| `mouse_select` | bool | `true` | Drag the left button over the log to select it; the selection is copied to the clipboard on release. The copied range is what was highlighted at release. Only active while `mouse_scroll` is on |
| `copy_command` | string | `""` | Command a copied selection is piped to (e.g. `"wl-copy"`, `"xclip -selection clipboard"`). Empty writes it to the terminal as OSC 52, which works over SSH — inside tmux both the bare and the passthrough form are written, and `agent-cli doctor` reports which tmux settings deliver each |
| `logo_theme` | string | `"ocean"` | Colour theme of the startup logo: `"ocean"`, `"ember"` or `"matrix"`. An unknown name shows the default `"ocean"` and `agent-cli doctor` names it. See "The startup logo" in [`doc/usage.md`](usage.md) |
| `logo_animation` | string | `"decode"` | Animation of the startup logo: `"decode"` (the standard animation — the decode animation followed by the sweep animation) or `"none"` (no animation). An unknown name shows the default `"decode"` and `agent-cli doctor` names it |

### `[shell]`

Running a command typed at the prompt with `!<command>` (see [`doc/usage.md`](usage.md), "Running Shell Commands (`!`)"). This is your own command, not a tool call the model asked for, so it is not subject to the approval gate or to `[tools] enabled`.

| Key | Type | Default | Description |
|------|----|------|------|
| `enabled` | bool | `true` | Run `!<command>` typed at the prompt. When false, such a line is sent to the model as an ordinary prompt |
| `timeout_ms` | integer | `120000` | Stop a command that runs longer than this (the whole job is killed) |
| `max_output_kb` | integer | `256` | How much of the output the model is given. The screen always shows all of it; this bounds only the copy that enters the conversation, keeping the end of the output |
| `context` | bool | `true` | Hand the command and its output to the model as context, so the next question can refer to it. No turn is started by it |

```toml
[shell]
enabled       = true
timeout_ms    = 120000
max_output_kb = 256
context       = true
```

The defaults for `timeout_ms` and `max_output_kb` match `[tools.bash]`, so a command you run and a command the model runs behave the same way until you change one.

### `[spawn]`

Two things: how many sub-agents answer your prompts in the interactive start, and how far an agent may go in creating agents of its own with the `spawn` tool (see [`doc/tools.md`](tools.md)).

**Interactive start.** `max_children` is the number of sub-agents, and so the number of prompts that run at the same time; further prompts wait. `0` acts as `1` here. `1` makes prompts run one after another in one sub-agent, which avoids sub-agents overwriting each other's edits. Agents made with `/spawn` do not count, and the other two keys do not apply. See [`doc/usage.md`](usage.md#main-agent-and-sub-agents).

**The `spawn` tool.** All three keys bound the tool — the path the model takes on its own. The `agent-cli spawn` subcommand and the REPL's `/spawn` are a person deciding and are not bounded. For the tool the keys have no effect until `"spawn"` is in `[tools] enabled` (it is opt-in).

| Key | Type | Default | Description |
|------|----|------|------|
| `max_children` | integer | `4` | Interactive start: sub-agents at the same time, at least 1. `spawn` tool: live direct children one agent may have; a child that has exited frees its slot, and `0` disables autonomous spawning |
| `max_depth` | integer | `2` | Generations of tool-spawned agents: with `2`, a root spawns a child and that child spawns a grandchild, which may not spawn further. `0` disables autonomous spawning |
| `exit_when_idle` | bool | `true` | Peers launched by the `spawn` tool end their own session once their queue is quiet (`--exit-when-idle`); the tool's `exit_when_idle` argument overrides it per launch. Like the two keys above it does not reach the other paths: `agent-cli spawn` launches its peer with `--exit-when-idle` only when the flag is given, and `/spawn` always sets it |

```toml
[spawn]
max_children   = 4
max_depth      = 2
exit_when_idle = true
```

When either limit is reached the `spawn` tool returns an error naming the limit and the current count; no process is created. An agent frees a slot with `stop_agent`.

The limits matter because a spawned peer runs headless — it auto-approves its own tool calls — and inherits this agent's config chain, so a `spawn`-enabled agent produces `spawn`-enabled children. It also inherits the `[permissions]` rules, which are the only gate a headless agent has. Note that an agent started with `agent-cli spawn` is the root of its own tree at depth 0, so `max_depth` bounds each tree rather than the machine.

### `[permissions]`

Per-call rules for tools the model asks to run. Optional throughout: with no rules and no `default_mode`, every call goes to the y/N approval prompt exactly as it did before this section existed. Full reference in [§12](#12-permissions-allow-and-deny-rules).

| Key | Type | Default | Description |
|------|----|------|------|
| `deny` | array | `[]` | Rules that refuse a call outright. Outranks `allow`, `default_mode`, **and** `auto_approve_tools` / `/auto on` |
| `allow` | array | `[]` | Rules that run a call without asking |
| `default_mode` | string | `"ask"` | What happens to a call no rule matched: `"ask"` / `"allow"` / `"deny"`. `defaultMode` is accepted as an alias — see [§1](#1-configuration-file-location-and-resolution-order) for how the two spellings layer |

```toml
[permissions]
deny  = ["bash(rm -rf ~*)", "read(.env*)"]
allow = ["bash(git status:*)"]
default_mode = "ask"
```

`deny` and `allow` are the two arrays that **union** across config layers rather than being replaced — see [§1](#1-configuration-file-location-and-resolution-order).

### `[history]`

Opt-in hybrid history-window management. When `enabled = false` (default), the
full conversation is replayed verbatim every turn (unchanged behavior). In the
interactive start this applies to the conversation of each sub-agent.

| Key | Type | Default | Description |
|------|----|------|------|
| `enabled` | bool | `false` | Master switch. When false, no summarization or trimming occurs |
| `max_context_tokens` | int | `24000` | Approx. budget (estimated tokens ≈ chars/4). Compaction runs when exceeded. In the interactive start it is also the most that is passed along to a sub-agent of the conversation it does not know, **even with `enabled = false`** |
| `keep_recent_turns` | int | `6` | Most-recent messages always kept, verbatim unless a huge tool result among them has to be cut (§11; the system/persona prefix is always kept too) |

See §11 for the compaction algorithm.

### `[mcp]` / `[[mcp.servers]]`

Model Context Protocol (MCP) **client** configuration. On `run` / `serve`,
agent-cli connects each enabled server — over **stdio** (a launched subprocess,
the default) or **http** (Streamable HTTP to a URL) — discovers its tools via the
MCP handshake, and registers each one under the namespaced name
`mcp__<server>__<tool>`. Omitting the section (no servers) leaves behaviour
unchanged. Only MCP **tools** (not resources/prompts) are consumed; Linux-only.

`[mcp]` (optional, global):

| Key | Type | Default | Description |
|------|----|------|------|
| `init_timeout_ms` | int | `15000` | Per-server handshake + `tools/list` timeout, in milliseconds. A server exceeding it is skipped |

`[[mcp.servers]]` (one table per server):

| Key | Type | Default | Description |
|------|----|------|------|
| `name` | string | — (required) | Logical name; used in the tool namespace `mcp__<name>__<tool>` |
| `transport` | string | `"stdio"` | Transport kind: `"stdio"` or `"http"` |
| `enabled` | bool | `true` | Whether the server is connected |
| `command` | string | — (required for stdio) | Executable to launch (resolved on `PATH` or an absolute path). **stdio only** |
| `args` | string[] | `[]` | Arguments passed to `command`. **stdio only** |
| `env` | table | `{}` | Extra environment variables merged onto the inherited environment. **stdio only** |
| `cwd` | string | unset | Working directory for the child (`~` / env expansion applied). **stdio only** |
| `url` | string | — (required for http) | HTTP endpoint (Streamable HTTP). **http only** |
| `headers` | table | `{}` | Static request headers sent on every HTTP call. **http only** |
| `api_key_env` | string | unset | Env var whose value is sent as `Authorization: Bearer <value>`. **http only** |

The `http` transport POSTs JSON-RPC to `url` and accepts either a single
`application/json` reply or a `text/event-stream` (SSE) reply; it echoes the
`Mcp-Session-Id` returned by `initialize` on subsequent requests. Only the
single-endpoint Streamable HTTP transport is supported (no legacy two-endpoint
HTTP+SSE, no OAuth — use `api_key_env`/`headers` for auth).

MCP tools are **not** gated by `[tools] enabled` (that list governs only the
built-ins); a declared, enabled server's tools are available by default, subject
to the persona `allowed_tools` / `denied_tools` filter (which may name an
individual `mcp__…` tool). MCP tool calls pass through the normal approval gate.
A server that fails to launch, handshake, or list is logged and skipped, so a bad
server never aborts startup. In the interactive start every sub-agent connects
all enabled servers itself: a stdio server runs once per sub-agent, and a skipped
one is not reported on screen (`agent-cli mcp list` shows it).

```toml
[mcp]
init_timeout_ms = 15000

[[mcp.servers]]                 # stdio
name    = "filesystem"
command = "npx"
args    = ["-y", "@modelcontextprotocol/server-filesystem", "/home/user"]
# env     = { EXAMPLE = "1" }
# cwd     = "/home/user"
# enabled = true

[[mcp.servers]]                 # http (Streamable HTTP)
name        = "remote"
transport   = "http"
url         = "https://example.com/mcp"
# headers     = { X-Example = "1" }
# api_key_env = "REMOTE_MCP_TOKEN"       # -> Authorization: Bearer <value>
```

Inspect configured servers with `agent-cli mcp list` (and `agent-cli doctor`).
See [`doc/usage.md`](usage.md#mcp-servers).

## 4. Complete Examples

### 4.1 Minimal Configuration (claude)

```toml
[provider]
kind = "claude"

[provider.claude]
api_key_env = "ANTHROPIC_API_KEY"
```

### 4.1b Minimal Configuration (OpenCode Go)

```toml
[provider]
kind = "opencode-go"

[provider.opencode]
api_key_env = "OPENCODE_API_KEY"
```

### 4.1c Minimal Configuration (a provider of your own)

```toml
[provider]
kind = "acme"          # or: agent-cli --provider acme

[provider.acme]
model       = "some-model"
base_url    = "https://example.invalid/v1"
api         = "openai"        # "openai" = Chat Completions, "anthropic" = Messages
api_key_env = "ACME_API_KEY"  # optional on "openai", needed on "anthropic"
```

### 4.2 Recommended Configuration (claude as primary, ollama reserved for verification)

```toml
[provider]
kind = "claude"

[provider.claude]
api_key_env = "ANTHROPIC_API_KEY"
model       = "claude-opus-5-5"
thinking    = true

[provider.ollama]
model    = "glm-5.3-flash:cloud"
base_url = "http://127.0.0.1:11434"

[runtime]
auto_approve_tools = false
log_dir            = "~/.local/share/agent-cli/logs"

[tools]
enabled = ["bash", "read", "write", "send_to", "list_agents", "stop_agent", "monitor", "edit", "glob", "grep", "websearch", "webfetch"]

[tools.bash]
timeout_ms    = 120000
max_output_kb = 512

[ui]
show_thinking    = "collapsed"
show_progress    = true
show_tool_results = true
color            = "auto"
mouse_scroll     = true
scrollback_lines = 2000

[shell]
enabled       = true
timeout_ms    = 120000
max_output_kb = 256
context       = true

[spawn]
max_children   = 4
max_depth      = 2
exit_when_idle = true
```

### 4.3 Full-featured Configuration

```toml
[provider]
kind = "claude"

[provider.claude]
api_key_env = "ANTHROPIC_API_KEY"
model       = "claude-opus-5-5"
base_url    = "https://api.anthropic.com"
thinking    = true

[provider.codex]
api_key_env = "OPENAI_API_KEY"
model       = "gpt-5.6-terra"
base_url    = "https://api.openai.com/v1"

[provider.ollama]
model    = "glm-5.3-flash:cloud"
base_url = "http://127.0.0.1:11434"

[provider."llama.cpp"]
model    = "default"
base_url = "http://127.0.0.1:8080"

[runtime]
auto_approve_tools  = false
log_dir             = "~/.local/share/agent-cli/logs"
registry_dir        = "/tmp/agent-cli"
agents_dir          = "~/.config/agent-cli/agents"
persona_file        = ""
max_tool_iterations = 48                            # Multi-step orchestrator assumed
commands_dir        = ".agent-cli/commands"         # Custom slash commands (*.md)

[tools]
enabled = ["bash", "read", "write", "send_to", "list_agents", "stop_agent", "monitor", "edit", "glob", "grep", "websearch", "webfetch"]

[tools.bash]
timeout_ms    = 120000
max_output_kb = 256

[tools.websearch]
api_key_env = "TAVILY_API_KEY"
endpoint    = "https://api.tavily.com/search"
provider    = "tavily"

[ui]
show_thinking    = "expanded"
show_progress    = true
show_tool_results = true
color            = "auto"
mouse_scroll     = true
scrollback_lines = 2000

[shell]
enabled       = true
timeout_ms    = 120000
max_output_kb = 256
context       = true

[spawn]
max_children   = 4
max_depth      = 2
exit_when_idle = true

[history]
enabled            = true
max_context_tokens = 24000
keep_recent_turns  = 6

[mcp]
init_timeout_ms = 15000

[[mcp.servers]]
name    = "filesystem"
command = "npx"
args    = ["-y", "@modelcontextprotocol/server-filesystem", "/srv/data"]
enabled = true
```

## 5. API Key and Secret Management

`agent-cli` **never writes API key values in the configuration file**. `api_key_env` specifies the **environment variable name**, and the actual value is retrieved from that environment variable.

### 5.1 Setting in Shell

```bash
export ANTHROPIC_API_KEY="sk-ant-..."
export OPENAI_API_KEY="sk-..."
agent-cli run
```

### 5.2 `direnv` `.envrc`

Example of switching values specific to a project directory:

```bash
# .envrc
export ANTHROPIC_API_KEY="$(pass anthropic/api_key)"
export AGENT_CLI_CONFIG="$PWD/agent-cli.toml"
```

### 5.3 `systemd EnvironmentFile`

```ini
# ~/.config/systemd/user/agent-cli@.service
[Service]
Type=simple
EnvironmentFile=%h/.config/agent-cli/secrets.env
ExecStart=%h/.local/bin/agent-cli run --name %i
```

Store API keys in `secrets.env` with `chmod 600`.

### 5.4 Notes

- **Never commit** plaintext secrets to a repository. Add `.env`, `.envrc`, and `secrets.*` to `.gitignore`.
- `agent-cli config show` outputs the environment variable name (`api_key_env`), so the API key itself is not leaked.

## 6. Multiple Profile Usage

You can switch configurations per project or per use case using `--config`.

```bash
# claude profile
agent-cli --config ~/profiles/claude.toml run --name alice

# ollama profile
agent-cli --config ~/profiles/ollama.toml run --name bob
```

### 6.1 Running as Independent Agents

By setting different `registry_dir` values, each profile operates in an independent namespace invisible to the other via `/list`.

```toml
# claude.toml
[runtime]
registry_dir = "/tmp/agent-cli/claude"

# ollama.toml
[runtime]
registry_dir = "/tmp/agent-cli/ollama"
```

### 6.2 Peer-to-Peer Communication

By sharing `registry_dir`, agents with different profiles can call each other via `/send`.

```toml
# Add the following to both configurations
[runtime]
registry_dir = "/tmp/agent-cli/team"
```

## 7. Bash Tool Tuning

To allow long-running jobs or commands that produce large output, adjust `[tools.bash]`.

```toml
[tools.bash]
timeout_ms    = 600000   # 10 minutes (value is in milliseconds; default 120000 = 2 minutes)
max_output_kb = 4096     # 4 MB
```

Notes:

- `timeout_ms` is milliseconds, not seconds. `1200000` is 20 minutes, not 20 seconds.
- Processes exceeding `timeout_ms` are force-killed, and the tool result is treated as a failure.
- stdout/stderr exceeding `max_output_kb` is truncated with `...[truncated]` appended to the end.
- To prevent the AI from accidentally invoking huge commands, it is recommended to also use interactive approval (`auto_approve_tools=false`).

## 8. UI Display Mode

In the interactive start, sub-agents do the work and their answers appear when they are complete (see [`doc/usage.md`](usage.md#main-agent-and-sub-agents)). `show_thinking` and `show_progress` have no effect there. `show_tool_results` decides only whether a tool call that runs without a question prints its one line, `[tool-call] <sub-agent> <tool> <arguments>`.

`ui.show_thinking` controls the display volume of thinking blocks (Claude's `thinking_delta` / Ollama's `message.thinking`). It is interpreted at `agent-cli` startup; unknown values (e.g., `"verbose"`) fall back to the default `"collapsed"`.

| Value | Behavior |
|----|------|
| `"collapsed"` (default) | Truncates each thinking delta to "first 80 characters + `...`"; if there is a newline, only the first line is shown. Displayed as a single line in the format `[thinking] <truncated>...` |
| `"expanded"` | Displays the full received thinking text in real time (`[thinking] <text>`) |
| `"hidden"` | Does not display thinking lines at all (discards `AgentEvent::Thinking` on the REPL side) |

`ui.show_progress` controls the progress indicator, which needs a turn in this process **and** stdin and stderr on a terminal. The interactive start has no such turn, and piped input or `agent-cli serve` has no such terminal, so the key matters only on a terminal that cannot be switched to raw mode. `true` (default) draws a spinner with the elapsed time and shortens tool lines; `false` prints them in full.

`ui.show_tool_results` controls whether the `[tool-call]` and `[tool-result]` lines are printed on screen at all:

| Value | Behavior |
|----|------|
| `true` (default) | The lines are printed |
| `false` | Neither line is printed — the whole `[tool-call]` / `[tool-result]` traffic is silenced |

The setting affects the screen only: the model receives every tool result in full, and the conversation log keeps the complete text.

`ui.color` controls the colour scheme described in [`doc/usage.md`](usage.md) ("Colours on Screen"). Unknown values fall back to the default `"auto"`.

| Value | Behavior |
|----|------|
| `"auto"` (default) | A stream is coloured when it is an interactive terminal, `NO_COLOR` is unset or empty, and `TERM` is set to something other than `dumb` |
| `"always"` | Colour is written even when the output is redirected to a file or a pipe. `NO_COLOR` does not override it — the setting is your own explicit instruction |
| `"never"` | No colour is ever written |

stdout and stderr are decided independently, so `agent-cli run > answer.txt` started from a terminal writes a plain file while the status display on screen keeps its colour. `agent-cli serve` never colours anything. Only the ANSI 16 colours are used, as foreground colours: the terminal's own palette decides the shades, and there is no background colour to clash with your theme.

`ui.mouse_scroll` and `ui.scrollback_lines` control the wheel scrollback described in [`doc/usage.md`](usage.md) ("Scrolling Back Through the Session"): the wheel scrolls the session log while the prompt line stays where it is.

| Setting | Behavior |
|----|------|
| `mouse_scroll = true` (default) | The terminal reports mouse events to agent-cli for the whole session: the wheel scrolls the log, dragging selects it (`mouse_select`). Your terminal's own selection stays available under its override, usually `Shift` |
| `mouse_scroll = false` | No mouse reporting at the prompt and no wheel scrollback; the wheel, selection and the terminal's own scrollback behave exactly as they did before the feature existed |
| `scrollback_lines` | How many lines of output are kept to scroll back over. `0` keeps none and disables the feature as completely as `mouse_scroll = false` |
| `mouse_select = true` (default) | Dragging the left button over the log selects it and copies the selection on release. `false` keeps the wheel but leaves dragging to the terminal |
| `copy_command` | Where a copied selection goes. Empty (the default) writes it to the terminal as OSC 52, which works over SSH; set it to a command — `"wl-copy"`, `"xclip -selection clipboard"` — and the text is piped to that instead |
| `logo_theme` | The colours of the startup logo: `"ocean"` (default), `"ember"` or `"matrix"` |
| `logo_animation` | The animation of the startup logo: `"decode"` (default — the decode animation followed by the sweep animation) or `"none"`. It plays only on a terminal with colour whose screen is wide and tall enough for the logo; with `"none"`, or where it cannot play, the logo is printed at once |

The scrollback needs stdin **and** stderr to be interactive terminals: with piped or redirected output, and in `agent-cli serve`, no transcript is kept and nothing changes. The keyboard is untouched — `↑` / `↓` stay on the input history and the arrows stay in the line being edited.

Configuration changes take effect after restarting `agent-cli`. Dynamic switching at runtime is not supported.

## 9. Common Configuration Mistakes and Diagnostics

### Symptom: Process exits immediately after startup

- Cause: The environment variable specified by `api_key_env` is not set. For `codex`, `strata`, `maya`, `coralbricks` and `llama.cpp`, an empty one counts as not set.
- Diagnosis: Run `agent-cli doctor`. It will display `api key env : ANTHROPIC_API_KEY ... NOT set`.
- Resolution: `export` the environment variable, or switch to a different `provider.kind`.

### Symptom: Other processes do not appear in `agent-cli list`

- Cause: `registry_dir` differs between processes, or the socket is stale.
- Diagnosis: Compare the `registry_dir` in `agent-cli config show` from both sides. Check `.sock` / `.json` files with `ls /tmp/agent-cli/`.
- Resolution: Restart with a shared `registry_dir` configuration.

### Symptom: `provider conn : FAIL` appears in `doctor`

- Where: `FAIL: …` stands on the line below `[doctor] provider conn   :`.
- Cause: API key is incorrect / local server is stopped / `base_url` is wrong.
- Diagnosis: Try `curl -s $base_url/health` manually.
- Resolution: Verify the URL, key, and server status.

### Symptom: Bash tool reports "timed out"

- Cause: `timeout_ms` was exceeded.
- Resolution: Increase `[tools.bash] timeout_ms`, or instruct the AI to use shorter commands.

### Symptom: Exits with `config file not found`

- Cause: A non-existent path was specified via `--config` or `AGENT_CLI_CONFIG` (explicit paths are not auto-generated).
- Resolution: Verify the path, or use the default path (`agent-cli setup` creates the file).

### Symptom: A configured `[provider.<name>]` section stops the start

Three errors name the section, and each names what it is about:

- `config error: [provider.acme] missing key "model"` (also `base_url`, `api`) — the section lacks one of the three keys it needs. Write the model, the URL and the wire; there is no default to fall back on.
- `config error: [provider.acme] missing key "api_key_env"` — the section speaks the `"anthropic"` wire and names no variable for its key. That wire always sends a key, so write `api_key_env = "…"`; no key of another variable is used in its place.
- `config error: [provider.acme] api "grpc" is not "openai" or "anthropic"` — the key `api` must carry one of those two words. Correct it, or leave `api` out to make the section an ordinary kept-and-ignored one.
- `provider error (acme): … env var ACME_API_KEY not set` — on the `"anthropic"` wire the key is required: add `api_key_env`, or set the variable it names. Blank counts as not set.

See [`doc/troubleshooting.md`](troubleshooting.md) "Config File Issues" for the same three with their remedies.

## 10. Applying Configuration Changes and Restarting

- Most settings are **loaded at process startup**, so restart `agent-cli` after making changes.
- The sub-agents of an interactive session read the configuration when **they** start. A changed file therefore reaches sub-agents started later in the same session, for example with another model. The `[permissions]` rules read by the main agent and `/auto` still decide about every tool call, so a new `allow` rule takes no effect before a restart.
- As exceptions, the following can be changed dynamically from a running REPL:
  - **Persona file**: Reload with `/reload-persona` in the REPL (conversation history is preserved). In the interactive start, new sub-agents take over the whole file; with piped input only the system prompt is updated.
  - **Tool approval skip**: `/auto on` / `/auto off` / `/auto status` in the REPL (overrides `auto_approve_tools` on the spot).
- `--provider` / `--model` / `--persona` / `--auto-approve-tools` can be overridden via CLI options (per process).

## 11. Context-efficiency Features (opt-in)

agent-cli replays the full conversation history to the provider on every send.
The exceptions are `claude-cli` and `codex-cli`, which send only new messages
while the program keeps the session.
For long sessions this grows cost/latency. Three **opt-in** features mitigate
this; all default OFF, and with every flag off behavior is byte-for-byte
unchanged.

### 11.1 Claude prompt caching — `[provider.claude] prompt_cache`

```toml
[provider.claude]
prompt_cache = true
```

Adds Anthropic `cache_control: {type:"ephemeral"}` breakpoints to the system
prompt, the last tool definition, and the last message's last content block
(≤ 3 of Anthropic's 4 allowed). The repeated prefix is then served from
Anthropic's cache (≈ 5-minute TTL) instead of being reprocessed each turn —
the full history is still sent, but cheaper/faster. No effect on other
backends.

### 11.2 opencode persistent session — `[provider.opencode] persistent_session`

```toml
[provider.opencode]
base_url           = "http://127.0.0.1:4096"   # local mode (no api_key_env)
persistent_session = true
```

Local mode only (ignored in cloud/Zen mode). Creates one OpenCode server
session and reuses its `session_id` across turns, sending only the new
user/tool turns instead of re-flattening the whole history (the server retains
prior context). The session is recreated when history is cleared (`/clear`) or
the system prompt changes; a stale-session server error triggers one
transparent recreate + resend. A new session is given the whole conversation.

### 11.3 Hybrid history-window management — `[history]`

```toml
[history]
enabled            = true
max_context_tokens = 24000
keep_recent_turns  = 6
```

Before each turn, if the estimated context (≈ chars/4) exceeds
`max_context_tokens`:

1. **Summarize:** the "old span" (everything after the system/persona prefix
   and before the last `keep_recent_turns` messages) is summarized by the LLM
   into a single summary message that replaces that span.
   If the rest of the history is over budget even without the summary, tool
   results in the kept messages that take more than half of the budget are cut.
   If the history is still over budget with the summary, the summary is left out
   and the old span is lost.
2. **Drop:** if there is no summary, the oldest old-span messages are dropped
   one at a time until under budget. If that is not enough, tool results are cut
   as in step 1.

The system/persona prefix and the most recent `keep_recent_turns` messages are
never summarized or dropped. A summary an earlier compaction left behind
(`[Summary of N earlier message(s)]`) is not part of that prefix: it belongs to
the old span, so a later compaction folds it into the new summary or drops it,
and a long session's history stays within the budget. Summarization is best-effort: a failed
summarization call degrades to drop-only and never fails the turn. A summary that was cut off or
broke off counts as failed. The REPL
prints an `[info]` line that tells whether the old messages were summarized or
dropped, and another one if tool results were cut (not in the interactive
start, where each sub-agent compacts its own conversation). Works with any provider.

> Provider-side note: at the network layer every send is still an independent
> request (claude/ollama/codex/opencode-cloud APIs are stateless); only the
> TCP/TLS socket is pooled. These features reduce *what* is reprocessed/sent,
> not the per-send request model. See [`doc/architecture.md`](architecture.md).
## 12. Permissions: allow and deny rules

Two gates stand between the model and a tool.

The **first** decides *which tools exist*: `[tools] enabled`, intersected with a
persona's `allowed_tools` and minus its `denied_tools`. It works at whole-tool
granularity, once, at startup — `bash` is present or absent for the session
(see [§3](#3-full-item-reference) and [`doc/personas.md`](personas.md)).

The **second** is `[permissions]`, and it is the finer one: for a tool that does
exist, may it run with the arguments the model chose? This is where "git is fine,
`rm -rf ~` never" is written down.

The whole section is **optional**. With no rules and no `default_mode`, every
call goes to the y/N approval prompt exactly as it did before the section
existed.

```toml
[permissions]
deny = [
  "bash(rm -rf ~*)",       # unrecoverable
  "bash(rm -rf /**)",
  "bash(npm publish:*)",   # a mistaken publish cannot be taken back
  "read(.env*)",           # secrets would land in the conversation log
]
allow = [
  "bash(git status:*)",
  "bash(git diff:*)",
  "grep",
]
default_mode = "ask"       # "ask" (default) | "allow" | "deny"
```

The comment beside each deny rule is the reason these lists live in `config.toml`
rather than in a JSON file: a deny rule's *why* matters as much as the rule.

### 12.1 Rule syntax

A rule is `tool` — every call of that tool, whatever its arguments — or
`tool(pattern)`. Patterns come in three shapes:

| Shape | Example | Matches |
|---|---|---|
| Command prefix | `bash(git:*)` | A command whose **leading words** are `git`. Matches `git status`, not `github-cli x`. For `bash` and `monitor` only; for other tools a colon is part of the name |
| Domain | `webfetch(domain:github.com)` | The URL's host, not `api.github.com`. `*` is allowed: `domain:*.github.com` is every subdomain, without `github.com` itself |
| Glob | `read(.env*)`, `bash(rm -rf ~*)` | A glob over the tool's gated argument. `*` also matches `/`, so `read(src/*)` covers every depth |

### 12.2 What each tool is gated on

Each tool has exactly one argument a pattern is matched against:

| Tool | Gated argument |
|---|---|
| `bash`, `monitor` | `command` |
| `read`, `write`, `edit` | `file_path` |
| `glob`, `grep` | `path` (absent means `.`) |
| `webfetch` | the host of `url` |
| `send_to` | `peer` |
| `stop_agent` | `agent` |
| `websearch`, `list_agents`, `spawn`, every MCP tool | none — only the bare `tool` form applies |

`glob` and `grep` are gated on `path` and **never** on their `pattern`, which is
a *search* pattern: `grep(secret)` would otherwise mean "may not search for the
word secret".

A pattern written against a tool that has no gated argument can never match, so
it is reported as a warning at startup rather than silently doing nothing.

**Paths.** A deny rule compares the path as the model wrote it **and** resolved:
`~`, variables, `.` and `..`, relative to the working directory. The pattern is
resolved in the same way. In `/home/alice/project`, `read(.env*)` therefore catches
`.env`, `./.env`, `src/../.env` and `/home/alice/project/.env` alike, but not
`sub/.env`: for the name in any directory write `read(**/.env*)`. The file need not
exist, because `write` and `edit` create files.

An allow rule is narrower. A path with `..` or a variable in it counts only as what
it resolves to, so `read(src/**)` does not allow `src/../.env`. And an allow rule
such as `read(src/**)` or `read(~/notes/**)` does not cover the same file written as
an absolute path. Models often write those, so add a rule with the absolute pattern:
`read(/home/alice/project/src/**)`.

For `grep` and `glob`, a deny rule for the contents of a directory, such as
`grep(priv/**)`, also stops a search of `priv` itself. It does not stop a search of
the directory above, which reads `priv` too, and a rule for single files such as
`grep(**/*.pem)` stops no search of their directory. To be sure, deny the bare
`grep` and `glob`. A `~` inside braces is not expanded and gives a warning.

**Commands.** A command is compared as text; only a program path or `~` at its very
beginning is resolved, so `bash(/home/alice/project/**)` covers `./run.sh` there, but
not `ls`. `bash(rm -rf ~*)` catches `rm -rf ~` and `rm -rf ~/x`, but not
`rm -rf /home/alice/x`; that takes `bash(rm -rf /**)`.

For a deny rule extra spaces make no difference, nor does the way the path of the
program is written: `bash(/home/alice/project/run.sh:*)` also stops `./run.sh`.

An allow rule is narrower here too. A program path with `..` in it counts only as what
it resolves to: `bash(scripts/*)` does not allow `scripts/../../x`. One with a
variable, quotes or wildcards is allowed only by a rule that names it in the same
text, or by one such as `bash(*)`; write `~/bin/*` instead of `$HOME/bin/*`. And
`bash(scripts/*)` does not cover the absolute path of the same program, nor
`bash(/home/alice/project/run.sh:*)` the short `./run.sh`.

A colon always makes a prefix of the words before it. `bash(npm run build:prod)`
matches that command, but also every other one that begins with `npm run build`.

**Hosts.** For `webfetch` only the host is compared, never the path or the port. A
rule that names more, such as `webfetch(https://github.com/**)`, can never match and
gives a warning. A `file://` address has no host: a deny rule such as
`webfetch(domain:*)` covers it, an allow rule with a pattern does not. A redirect to
another host is not followed; it takes a call of its own, which the rules see.
Capital letters, a final dot and forms such as `127.1` make no difference.
`localhost` and `127.0.0.1` are different hosts to a rule: name both. No pattern
covers `file://` addresses alone.

**Agents.** A rule for `send_to` or `stop_agent` may give the agent's name or its id.
A deny rule holds for both, an allow rule only for the one it gives.

A deny rule with a pattern also applies when the argument it is about is missing or
not a text; the refusal says so. Arguments that are not a JSON object are refused
before any rule.

### 12.3 Tool names

Names are matched **case-insensitively and ignoring `_`**, so `Bash` ≡ `bash`,
`WebFetch` ≡ `webfetch` and `SendTo` ≡ `send_to`. Rules copied from a Claude
Code `settings.json` therefore work unedited. agent-cli's own spelling —
lowercase, `snake_case` — is the canonical one. `/permissions` prints each rule
as you wrote it.

A rule naming a tool agent-cli does not have (Claude Code's `MultiEdit`, for
instance) is **inert and reported**, not fatal: a configuration that refused to
start would be a worse failure, and the warning is what stops it being silent.
This holds for `deny` and `allow` alike. The name of an MCP tool is not checked.
In an allow rule, the `__`
between server and tool counts: `mcp__me__cho` does not cover `mcp__m__echo`. A deny
rule ignores every `_`, so it covers both. A rule that begins with `mcp__` and has no
second `__` is reported as well.

A `*` works only inside the parentheses. In the **tool name** it matches no tool:
`*` and `mcp__*` cover nothing, and a `deny` written so refuses nothing. This is
reported as well. Name each tool in a rule of its own, an MCP tool as
`mcp__<server>__<tool>`.

### 12.4 Precedence

```text
1. The tool must exist         ([tools] enabled ∩ persona lists)
2. A matching deny  -> refused
3. A matching allow -> runs without asking
4. No match         -> default_mode
```

**A `deny` outranks `auto_approve_tools` and `/auto on`.** A denied call is
refused with `/auto on`, with `--auto-approve-tools`, and with
`[runtime] auto_approve_tools = true`. A deny list that a flag can switch off is
not a deny list — and this matters most for `agent-cli serve`, which
auto-approves unconditionally because it has no console to ask at, so a `deny`
is the only thing standing in front of it.

`default_mode = "ask"` hands the call to the ordinary approval flow, which
`auto_approve_tools` may still skip. Claude Code's other modes — `acceptEdits`
among them — have no agent-cli equivalent; they are accepted with a warning and
treated as `"ask"`. `defaultMode` is accepted as a spelling of `default_mode`.

In the interactive start the sub-agents apply the deny rules themselves and ask
the main agent about every other call. The rules the main agent read at its start
then decide, so a rule cannot be loosened during a session.

A refusal names the rule that caused it to the model and, with piped input, on
screen. In the interactive start it is in the log of the sub-agent:

```text
denied by permission rule: deny "bash(rm -rf ~*)"
```

### 12.5 What the rules do not cover

- **`!<command>` typed at the prompt** is your own command, not a tool call the
  model asked for. It is never gated: a rule there would gate you against
  yourself. See [`doc/usage.md`](usage.md).
- **Claude Code's own tools** (backend `claude-cli`) run inside Claude Code,
  where agent-cli has nothing to gate. Use that backend's own
  `permission_mode` / `tools` / `allowed_tools` / `disallowed_tools` — see
  [`doc/providers/claude-cli.md`](providers/claude-cli.md).
- **Codex's own tools** (backend `codex-cli`) run inside Codex in the same way.
  Use its `sandbox` / `add_dir` / `approval_policy` — see
  [`doc/providers/codex-cli.md`](providers/codex-cli.md).

The tools of agent-cli that these two programs call through
[`agent_tools`](#agent_tools) are covered like any other call.

### 12.6 A guardrail, not a sandbox

These rules stop mistakes. They do not stop a determined adversary, and nothing
in their design pretends otherwise. Only the leading words of a command are
inspected, so `bash(rm:*)` does not stop:

```bash
/bin/rm -rf x            # a different first word
sh -c 'rm -rf x'         # rm is not the leading word
cd x && rm -rf .         # only the first command is inspected
./cleanup.sh             # a script that calls rm
"rm" -rf x               # quoted
X=1 rm -rf x             # something before it; sudo is the same
```

A rule with options in it knows them in one order only: `bash(rm -rf ~*)` does not
stop `rm -fr ~`, nor `rm -rf "$HOME"`.

An allow rule looks no further either, and there it matters more, because nobody is
asked:

- What follows the allowed words also runs: `bash(git status:*)` allows
  `git status && rm -rf .`, and `git status ; rm -rf .` as well.
- Only the path of the program is resolved, not the paths behind it:
  `bash(python scripts/*)` also allows `python scripts/../../x.py`.

Nor do the rules cover:

- **the directory above a denied one**: `grep(priv/**)` does not stop a `grep` that
  starts above `priv`;
- **symbolic links**: the path is compared, not the file it leads to;
- **other names of a host**: a rule for `localhost` does not cover `127.0.0.1`;
- **the same thing done with another tool**: `read(.env*)` stops neither `bash` with
  `cat .env`, nor `grep` in the directory above, nor `webfetch` with a `file://`
  address, and `bash(rm:*)` does not cover `monitor`. Write a rule for each tool.

If you need a boundary that holds against something actively trying to get
around it, run agent-cli in a container.

### 12.7 Inspecting the rules in force

`/permissions` in the REPL prints the config chain, the merged `deny` and
`allow` lists, the effective `default_mode`, and every warning. `agent-cli
doctor` reports the config chain, the number of rules, `default_mode` and the
warnings from outside a session. Rules are read at startup;
changing them takes a restart.

Remember that `deny` and `allow` **union** across config layers (see
[§1](#1-configuration-file-location-and-resolution-order)), so a project file
adds to your machine-wide rules and cannot remove them.
