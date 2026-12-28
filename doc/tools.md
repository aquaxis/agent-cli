# Tool Reference (`tools.md`)

Describes the argument schemas, return values, limitations, and approval flow for `agent-cli` built-in tools. The tool set is aligned with Claude Code's tools.

## Common Specifications

- Tools are called by the AI with JSON-formatted input.
- Return values are represented as `{"ok": bool, "content": string}` in `ToolOutput`, where `content` is passed back to the AI on the next provider call. Tools that return structured results, such as `bash`, embed a JSON string in `content`.
- Approval flow: When `auto_approve_tools=false` (default), a y/N prompt is obtained via the REPL input loop before execution. See "Tool Execution Approval" below for details. When denied, `user denied tool execution` is returned to the AI.
- Available tools can be controlled via the persona's `allowed_tools`/`denied_tools` (see [`doc/personas.md`](personas.md) §5).

### Which backends see these tools

The tools below are `agent-cli`'s own registry. They are offered to the
model by the HTTP backends (`claude`, `codex`, `strata`, `maya`,
`coralbricks`, `ollama`, `opencode`, `opencode-go`, `llama.cpp`), which return `tool_use` requests that `agent-cli`
executes through the approval flow described below.

In the two-level interactive start the main agent's sub-agents see this same
registry with no `spawn` tool, so an agent that is to create peers runs
outside those two levels (see the `spawn` tool below).

The `claude-cli` and `codex-cli` backends are different, because Claude Code and
Codex carry tools of their own. They run those themselves and report them
afterwards. Of the tools below they get only the ones that `agent_tools` names:

| Backend | The program's own tools | Tools of agent-cli without `agent_tools` |
|---|---|---|
| `claude-cli`, `mode = "delegation"` | yes, restricted with `tools` / `allowed_tools` / `disallowed_tools` / `permission_mode` | in the interactive start `send_to`, `list_agents`, `stop_agent`; otherwise none |
| `claude-cli`, `mode = "gateway"` or `tools = []` | none, except MCP servers named in `extra_args` | none |
| `codex-cli`, `transport = "app-server"` | yes, restricted with `sandbox` / `add_dir` / `approval_policy` | in the interactive start `send_to`, `list_agents`, `stop_agent`; otherwise none |
| `codex-cli`, `"items"` or `"oneshot"` | the same | none; naming some in `agent_tools` is an error at startup |

This document, the approval flow, `[permissions]` and a persona's
`allowed_tools` / `denied_tools` apply to the tools of agent-cli. None of them
restricts what Claude Code and Codex run themselves.

### Tools of agent-cli in Claude Code and Codex

`agent_tools` in `[provider.claude-cli]` and `[provider.codex-cli]` is a list:

| Value | Offered |
|---|---|
| left out | `send_to`, `list_agents`, `stop_agent`, but only in the interactive start and with the exceptions in the table above |
| tool names, such as `["send_to", "websearch"]` | these tools |
| `"mcp"` in the list | every tool of the `[mcp]` servers; a single one is named `mcp__<server>__<tool>` |
| `"all"` in the list | every tool this agent has |
| `[]` | none |

**Without the key, only the interactive start on a terminal offers tools** (its
sub-agents have them), because there you are asked at the prompt. `run` with piped
input, `one-shot`, `serve` and detached agents offer nothing until you write
`agent_tools`: a piped script would lose its next line as the answer to a
question, and `serve` and `one-shot` would run the calls without a question.
`serve` agents that are to reach each other through the model, such as a
[group](usage.md#groups), therefore need the key:

```toml
[provider.claude-cli]     # or [provider.codex-cli]
agent_tools = ["send_to", "list_agents", "stop_agent"]
```

A written list applies in every kind of start. It replaces the default one, so name `send_to` again if you want to
keep it. The key **only narrows**: `[tools] enabled`, the persona and `[mcp]`
decide first which tools there are. `spawn`, for example, has to stand in
`[tools] enabled` as well, and the interactive start never offers it. A name that
is no tool of this agent is left out with a warning.

**A call is run by agent-cli**, in its own process and working directory. It goes
through `[permissions]` and approval, and is shown and logged like any other tool
call. Who answers, where tools are offered:

| Start | A call that no rule decides |
|---|---|
| interactive | you are asked at the prompt, as for every tool; `/auto on` skips the question |
| `run` with piped input | the next input line is the answer |
| `serve`, `spawn`, `one-shot` | runs without a question; only a deny rule stops it |

Claude Code or Codex waits for the result and then goes on with the same turn.
`turn_timeout_secs` stands still while a question is open or the tool runs.
Several calls run one after the other. They do not count towards
`[runtime] max_tool_iterations`.

**Before you name more tools**, note where they run: `bash`, `monitor`, `write`,
`edit`, `webfetch`, `read`, `glob` and `grep` do not run in Codex's sandbox and do
not follow Claude Code's permission rules. `send_to` alone lets the model ask
another agent, which may have more rights, to do something. In the interactive
start you are asked first; a `serve` or `one-shot` agent sends without a question,
but only if you wrote `send_to` into `agent_tools`. To prevent it everywhere, deny
`send_to` or offer nothing:

```toml
[permissions]
deny = ["send_to"]        # the model is told that a rule refused the call

[provider.codex-cli]      # or [provider.claude-cli]
agent_tools = []          # no tools of agent-cli at all
```

See [`providers/claude-cli.md`](providers/claude-cli.md#tools-of-agent-cli) and
[`providers/codex-cli.md`](providers/codex-cli.md#tools-of-agent-cli) for what is
particular to each program.

## Tool Execution Approval

The approval y/N input/output is **integrated into the REPL's main input loop** (it does not read directly via `std::io::stdin().read_line()`). This prevents approval input from being confused with the user's normal prompt.

Mechanism:

1. The agent task sends `ApprovalRequest { asker, tool_name, args, response: oneshot::Sender<Verdict> }` to the input loop.
2. The input loop transitions state to `AwaitingApproval` and renders a `[tool approval] <tool> <args>` banner with `approve? [y/N]: `.
3. The input loop reads the next stdin line; only `y`/`yes` is treated as approval. Any other word is treated as denial and sent via `oneshot`. An empty line is a denial with piped input; in the interactive start it does nothing, and the question stays.
4. The agent task executes the tool according to the response, or returns `user denied tool execution`.

Approval skip (auto-approve) paths:

| Path | Example | When Applied |
|------|---------|-------------|
| Config file | `[runtime] auto_approve_tools = true` | At startup |
| CLI flag | `agent-cli run --auto-approve-tools` | Overrides at startup only |
| REPL command | `/auto on` | Immediate. `/auto off` returns to approval mode; `/auto status` shows current value |

In the implementation, `auto_approve` is shared between the agent and REPL as `Arc<AtomicBool>`, so it can be toggled at any time during the session via `/auto on`/`/auto off`.

## `spawn` (opt-in — not enabled by default)

Creates a detached agent-cli peer that runs headless in its own session and does
not depend on the current process. It is registered in the tool set but, unlike
the other tools, is **not** in the default `[tools] enabled`, because
autonomous process creation is more impactful than peer messaging; add `spawn`
to `[tools] enabled` to offer it to the model (a persona's `allowed_tools`, if it
has one, must name it too).
The interactive start never offers it, however the configuration is written:
its sub-agents there create no agents of their own, and the main agent makes no
model call that could ask for one. There you distribute work by entering several
prompts. An agent that is to create peers itself stays outside those two levels:
for example one started with `agent-cli spawn --name lead` and prompted with
`/send lead …`, or `agent-cli ask lead "…"`. The agents it creates
are ordinary detached peers ([`doc/architecture.md`](architecture.md) §7.1), not
sub-agents with a link to a main agent.
It is the tool-level equivalent of the `agent-cli spawn` subcommand /
`/spawn` REPL command (see [`usage.md`](usage.md) "Detached agents").

### Arguments

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `name` | string | No | Display name for the new agent |
| `provider` | string | No | Backend override (`claude` / `claude-cli` / `codex` / `codex-cli` / `strata` / `maya` / `coralbricks` / `ollama` / `opencode` / `opencode-go` / `llama.cpp`), or the name of a `[provider.<name>]` section with `api` — a provider of your own (see [`config.md`](config.md#provider-name-a-provider-of-your-own-configured-provider)) |
| `model` | string | No | Model override |
| `persona` | string | No | Persona file path |
| `group` | string | No | Group id for the new agent; omit to inherit this agent's group (see [`usage.md`](usage.md) "Groups") |
| `prompt` | string | No | Initial prompt delivered to the new agent (fire-and-forget); use `send_to` for a reply |
| `exit_when_idle` | boolean | No | Whether the new agent ends its session once its work is done; omit for `[spawn] exit_when_idle` (default `true`) |

### Return

`ok` with the new agent's `id` / `name` / `provider` / `model` / `socket`. The
new agent shares this agent's config file (hence the same `registry_dir`), so it
is immediately reachable with `send_to`, visible to `list_agents` and stoppable
with `stop_agent`. It runs headless and therefore auto-approves its own tool
execution. When `group` is omitted the new agent inherits this agent's group, so
a model spawning a fleet keeps the whole cohort under one recognizable group id.

### Limits

Autonomous creation is bounded by `[spawn]` (see [`config.md`](config.md)):
`max_children` live direct children per agent (default 4) and `max_depth`
generations of tool-spawned agents (default 2). When either is reached the tool
returns an **error** naming the limit, its configured value and the current
count — no process is created and the turn continues:

```
child limit reached: 4 live child agent(s) and [spawn] max_children is 4. Stop one
with stop_agent before creating another, or reuse an existing child with send_to.
```

Stopping a child frees its slot immediately. Either limit set to `0` disables
autonomous creation entirely. The limits bind **this tool only**: the
`agent-cli spawn` subcommand and the REPL's `/spawn` are a person deciding and
are not bounded.

## `list_agents`

Lists the agents this agent created — the peers it spawned, and the peers those
spawned. Read-only: one registry scan, with agents that have exited already
pruned. It is enabled by default.

Only this agent's **own tree** is shown. Peers created by someone else — a
sibling, the agent that created this one, an unrelated session — are not this
agent's to manage and do not appear. Use `agent-cli list` for the whole machine.

### Arguments

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `scope` | string | No | `"children"` for direct children only; `"subtree"` (default) for every agent below this one |

### Return

`ok` with one line per agent — id, name, provider/model, group, depth, and
whether it is a direct `child` or a deeper `descendant (via <name>)`:

```
agent-01M27QQ4BX…  name=worker  provider=ollama model=glm-5.3-flash:cloud  group=-  depth=1  child
```

An empty tree returns `ok` with `no agents below this one` — nothing to manage
is an answer, not a failure. A descendant whose intermediate agent has exited is
still listed, marked `no longer running`, because it is still this agent's to
stop.

## `stop_agent`

Stops an agent this agent created, shutting it down gracefully (the same path
the `agent-cli stop` subcommand uses). Enabled by default.

It reaches **only the caller's own subtree**. A sibling, the agent that created
the caller, the caller itself and any unrelated peer are refused with a reason,
so an agent can undo what it did and nothing more:

```
"reviewer" is not in your tree: you did not create it. You can only stop agents
you spawned; list_agents shows them.
```

This is a guard against the model's mistakes, not a security boundary: anyone
who can write to the registry directory can already start processes. A person
keeps the unrestricted `agent-cli stop` and the REPL's `/stop`.

### Arguments

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `agent` | string | Yes | Agent id or display name, as shown by `list_agents` |

### Return

`ok` with the agent's id and name and what became of it: `stopped …`;
`asked … to stop; it is still finishing and then ends by itself` if it has not
ended within 6 s; or, if it could not be reached, that it was sent `SIGTERM` and
its end is not confirmed. Otherwise an error naming why it was refused (not in
this agent's tree, no such agent, or the caller itself).
Stopping an agent that has children of its own leaves those running; they stay
in the caller's subtree and can be stopped next.

## `bash`

Executes a bash command (equivalent to Claude Code `Bash`).

### Arguments

| Key | Type | Required | Default | Description |
|-----|------|----------|---------|-------------|
| `command` | string | Yes | -- | Command body to execute (runs via `bash -lc <command>`) |
| `description` | string | -- | -- | Clear description of what the command does |
| `timeout_ms` | integer | -- | `[tools.bash] timeout_ms` (default 120000) | Per-invocation timeout in milliseconds |
| `run_in_background` | bool | -- | `false` | Not offered to the model and refused if sent; use the `monitor` tool |

### Return Value (`content` is a JSON string)

```json
{
  "exit_code": 0,
  "stdout": "...",
  "stderr": "..."
}
```

When `stdout`/`stderr` exceeds `[tools.bash] max_output_kb`, `...[truncated]` is appended.

### Limitations

- Runs via `bash -lc`, so `bash` must be installed.
- On timeout, on a cancel and when agent-cli ends, the command and everything it started get `SIGTERM`, and `SIGKILL` 0.3 s later if they are still there. A background process whose shell has already ended is included if it still writes to the command's output; one with its output redirected, or with a cleared environment, runs on. Nothing is ended if agent-cli itself is killed with `SIGKILL`.
- On timeout the result is `ok=false` with `timed out after <N> ms: <command>`.
- The variable `AGENT_CLI_COMMAND` in the command's environment serves to recognise its processes.
- For work that is to outlive agent-cli, use `run_in_background` of the `monitor` tool.
- When `auto_approve_tools=false` (default), interactive y/N approval is required (see "Tool Execution Approval" above). Can be disabled for the session with `/auto on`.

### Example

```json
{"name":"bash","arguments":{"command":"ls /tmp"}}
```

## `read`

Reads a UTF-8 text file (equivalent to Claude Code `Read`). Output is line-numbered (`cat -n` style).

### Arguments

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `file_path` | string | Yes | Target path. Expands `~` and environment variables |
| `offset` | integer | -- | 1-based line number to start reading from |
| `limit` | integer | -- | Number of lines to read |

### Return Value

Returns line-numbered UTF-8 text in `content`. For binary or non-UTF-8 files, returns `ok=false` with `binary or non-UTF-8 file: <path>`.

### Notes

- The read content is returned to the AI via the tool-result feedback loop in `process_turn()` (the `ToolOutput.content` is pushed to history as a `Message::ToolResult` and re-sent on the next provider call).
- Image/PDF support is out of scope; text files only.

### Example

```json
{"name":"read","arguments":{"file_path":"./Cargo.toml","limit":40}}
```

## `write`

Writes UTF-8 text to a file (equivalent to Claude Code `Write`). Overwrites any existing content.

### Arguments

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `file_path` | string | Yes | Destination path |
| `content` | string | Yes | Content to write |

### Return Value

On `ok=true`, returns `wrote <path>` in `content`.

### Notes

- Parent directories are created automatically (`mkdir -p`).
- Overwrites existing files by default (matches Claude Code `Write`).

## `edit`

Performs an exact string replacement in a file (equivalent to Claude Code `Edit`).

### Arguments

| Key | Type | Required | Default | Description |
|-----|------|----------|---------|-------------|
| `file_path` | string | Yes | -- | Target path |
| `old_string` | string | Yes | -- | Exact text to replace (must be unique unless `replace_all`) |
| `new_string` | string | Yes | -- | Text to replace it with |
| `replace_all` | bool | -- | `false` | Replace every occurrence |

### Return Value

On `ok=true`, returns `replaced <N> occurrence(s) in <path>`. On `ok=false`, returns an error (`old_string not found`, `old_string is not unique (<n> occurrences)`, or `old_string and new_string must differ`).

## `send_to`

Sends a message to an agent in another process (a peer). The sender chooses how
it is delivered — and what it costs the peer.

### Arguments

| Key | Type | Required | Default | Description |
|-----|------|----------|---------|-------------|
| `peer` | string | Yes | -- | Destination agent-id or display name |
| `text` | string | Yes | -- | Message body |
| `delivery` | string | -- | `"prompt"` | `"prompt"` / `"report"` / `"ask"` — see below |
| `wait_reply` | bool | -- | `false` | Deprecated alias for `delivery="ask"`; still honoured |

| `delivery` | What the peer does | What comes back here |
|---|---|---|
| `"prompt"` (default) | Runs a turn and answers in its own session | `delivered to <id> as a prompt` |
| `"report"` | **Adds it to its conversation and runs no turn** | `reported to <id> (…it runs no turn and sends no answer)` |
| `"ask"` | Runs a turn and sends the answer back | the peer's answer text; if an earlier answer of that turn was cut off, `warning: …` lines and `reply:` stand before it |

Pick by what the message *is*: `"ask"` when you need an answer, `"report"` when
you are handing over a finished result, `"prompt"` when the peer should act on it
in its own session. A result sent as a prompt makes the peer spend a turn
composing an answer nobody reads.

### Return Value

The delivery used, or the peer's answer for `"ask"`. On failure, an error message
(e.g. `peer not found by id or name: ...`). An unknown `delivery` value is an
error naming the three valid ones rather than a guess.

### Notes

- Destination resolution scans `<agent-id>.json` files under `registry_dir`.
- `"prompt"` and `"report"` are asynchronous: success means the peer acknowledged receipt, not that it has finished with it.
- On the receiving side, a prompt sent with this tool is prefixed with `[peer prompt from <agent-id>]` and a report with `[peer report from <agent-id>]`, so an agent that receives several can tell them apart. A prompt from `/send`, `agent-cli send` or `agent-cli ask` can also carry a name: `[peer prompt from <name> (<agent-id>)]`.
- `"report"` against an agent-cli older than this feature is delivered **as a prompt instead**, and the tool result says so: the text still arrives, but that peer will answer it rather than only record it.
- A message arriving while the peer is mid-turn is **never lost**: peer messages are queued in arrival order behind whatever it is doing. A report is added to the conversation before the next request of the running turn, or after the turn if there is none; with `claude-cli` and `codex-cli` always after it, and in an interactive start it reaches the model with the next prompt. A prompt opens the next turn. Cancelling a turn does not discard what is queued behind it.

### Distributing work to child agents

The three deliveries make the fan-out pattern cheap. It needs `spawn`, which is
opt-in (see above):

1. `spawn` a child per task, passing its task as the tool's `prompt` argument — the children then work **in parallel**, and each one already knows the id of the agent that created it (it is in the header of that first message).
2. Tell each child, in that prompt, to report its result back with
   `send_to` using `delivery="report"`.
3. Each result arrives in the parent as one line — `[info] peer report from … : N characters added to the conversation` — and is added to its conversation **without costing it a turn**.
4. Ask the parent once to combine them. It answers from a conversation that already holds every report.

Without step 2's `"report"`, every result would arrive as a prompt and the parent
would run a turn per result, answering messages that have no recipient. Note that
tool calls within one turn run sequentially, so collecting with
`delivery="ask"` waits for one child at a time; reporting avoids the wait
entirely.

A report also wakes nothing: an idle parent reads it on its next
turn, which normally arrives with the user's next prompt. A child whose parent
must act on the result right away — an unattended run, nobody waiting to ask —
can send the report and then a one-line doorbell with `delivery="prompt"`:
`report sent` is enough. The doorbell's forced turn
opens with the report already in the parent's conversation and the parent acts
on it then. Each doorbell still costs the parent one turn, so keep the
report-only default while a user is around, and write the doorbell rule into
the same spawn prompt that asks for the report.

## `monitor`

Runs a long-running shell command and collects its stdout lines, returning them when the command exits or the timeout elapses (equivalent to Claude Code `Monitor`).

### Arguments

| Key | Type | Required | Default | Description |
|-----|------|----------|---------|-------------|
| `command` | string | Yes | -- | Shell command whose stdout lines are streamed |
| `description` | string | -- | -- | What is being monitored |
| `timeout_ms` | integer | -- | 60000 | Kill the command after this many milliseconds |
| `run_in_background` | bool | -- | `false` | Run detached; return immediately |

### Return Value

On `ok=true`, returns the collected stdout lines joined by newlines. On timeout, returns `ok=false` with the partial output plus `...[timed out after <N> ms]`. The command and everything it started are then ended as with `bash`, also on a cancel and when agent-cli ends; what `run_in_background` started goes on. Output on stderr is discarded. Bytes that are not UTF-8 are replaced.

## `glob`

Finds files matching a glob pattern (equivalent to Claude Code `Glob`). Supports `*`, `**`, `?`, and `[..]`.

### Arguments

| Key | Type | Required | Default | Description |
|-----|------|----------|---------|-------------|
| `pattern` | string | Yes | -- | Glob pattern (`*` does not cross `/`; `**` does) |
| `path` | string | -- | current dir | Directory to search in |
| `output_mode` | string | -- | `content` | `content` / `files_with_matches` / `count` |

### Return Value

`content`/`files_with_matches`: sorted matching paths, one per line. `count`: the number of matches.

## `grep`

Searches file contents for a regex pattern (equivalent to Claude Code `Grep`).

### Arguments

| Key | Type | Required | Default | Description |
|-----|------|----------|---------|-------------|
| `pattern` | string | Yes | -- | Regular expression to search for |
| `path` | string | -- | current dir | File or directory to search in |
| `glob` | string | -- | -- | File-name glob filter |
| `output_mode` | string | -- | `content` | `content` / `files_with_matches` / `count` |
| `-i` | bool | -- | `false` | Case-insensitive |
| `-n` | bool | -- | `true` | Show line numbers (content mode) |
| `-A` | integer | -- | -- | Lines of context after a match |
| `-B` | integer | -- | -- | Lines of context before a match |
| `-C` | integer | -- | -- | Lines of context around a match |
| `head_limit` | integer | -- | -- | Limit number of result lines (`content` mode only) |

### Return Value

`content`: matching lines as `file:line:content`; `file` is relative to `path`, or `path` as given if that is a file. `files_with_matches`: list of files with matches. `count`: total match count. Binary/non-UTF-8 files are skipped.

## `websearch`

Runs a web search (equivalent to Claude Code `WebSearch`). Requires `[tools.websearch]` configuration.

### Arguments

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `query` | string | Yes | Search query |
| `allowed_domains` | string[] | -- | Only include results from these domains |
| `blocked_domains` | string[] | -- | Exclude results from these domains |

### Return Value

Result entries (`- <title>: <url>\n  <snippet>`) in `content`. When unconfigured, returns `ok=false` with a configuration hint. A search is limited to 60 seconds.

### Configuration

```toml
[tools.websearch]
api_key_env = "TAVILY_API_KEY"
endpoint    = "https://api.tavily.com/search"
provider    = "tavily"
```

## `webfetch`

Fetches a URL, converts HTML to readable text, and returns it so the model can answer a prompt against the content (equivalent to Claude Code `WebFetch`).

### Arguments

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `url` | string | Yes | URL to fetch (`http://` is upgraded to `https://`; `file://` is supported) |
| `prompt` | string | Yes | Question to answer against the fetched content |

### Return Value

Returns `prompt: <prompt>\n\n<converted page text>` in `content`. The main conversation loop feeds this to the LLM, which answers `prompt`. On HTTP failure or non-text content, returns `ok=false`. The request is limited to 60 seconds, and text over 32,000 bytes is cut with `...[truncated]` at the end.

A redirect is followed on the same host only, at most five times. For another host the result is an error that names the address (`not followed: … redirects to …`), and the model has to call `webfetch` again with it, so that the rules and the approval apply to that host too.

## Tool Disabling and Permission Control

Two gates, with different jobs.

**Which tools exist**, decided once at startup:

```text
[tools] enabled set
  ∩ persona.allowed_tools if specified
  \ persona.denied_tools if specified
= tools available to the agent
```

The current tool set can be checked with the REPL command `/tools`.

**What an existing tool may be asked to do**, decided per call from
`[permissions]` in `config.toml`:

```text
1. The tool must be in the set above
2. A matching [permissions] deny  -> refused, and never offered for approval
3. A matching [permissions] allow -> runs without asking
4. No match                       -> default_mode: ask (the y/N prompt) / allow / deny
```

A `deny` outranks `auto_approve_tools` and `/auto on`, which is what makes it
usable for `agent-cli serve` — a headless agent auto-approves unconditionally,
so a deny rule is the only gate it has. The rules in force are printed by
`/permissions`. Full reference in
[`doc/config.md` §12](config.md#12-permissions-allow-and-deny-rules).

Arguments that are not a JSON object are refused before step 2.

With no `[permissions]` section, step 2 and 3 never fire and step 4 is always
the y/N prompt — exactly the behaviour that predates the section.

The pre-rename names `shell`, `fs_read`, and `fs_write` are still accepted in
`[tools] enabled` and in persona `allowed_tools` / `denied_tools`; they are
canonicalised to `bash`, `read`, and `write`. Configuration files written before
the rename therefore keep working, but new files should use the canonical names.

## Default enabled set

The default `[tools] enabled` list registers twelve tools: `bash`, `read`, `write`, `send_to`, `list_agents`, `stop_agent`, `monitor`, `edit`, `glob`, `grep`, `websearch`, `webfetch`. `spawn` is the one built-in left out, because creating processes is more impactful than the rest; `list_agents` and `stop_agent` are in, because listing is read-only and stopping cannot reach outside the caller's own tree — together they are what makes enabling `spawn` reasonable. `websearch` degrades to a clear configuration error when `[tools.websearch]` is not set.