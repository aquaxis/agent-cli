# Claude Code Backend

This backend drives the locally installed **Claude Code CLI** (`claude`) as an
`agent-cli` provider. `agent-cli` spawns `claude` as a child process, feeds it
turns, and maps its output onto the usual `ProviderEvent` stream — so the REPL,
personas, peer IPC, conversation logging, and custom slash commands wrap around
Claude Code.

It has no API key of its own: it inherits whatever authentication Claude Code
already has on the machine.

> Not to be confused with the [`claude` backend](./claude.md), which is a direct
> HTTPS client for the Anthropic Messages API and has nothing to do with the
> Claude Code CLI.

## Prerequisites

- Claude Code installed and on `PATH` (or `bin` pointed at it)
- Claude Code already authenticated (`claude` runs without prompting)

Checked with real turns against Claude Code `2.1.358`.

## Configuration

```toml
[provider]
kind = "claude-cli"

[provider.claude-cli]
bin       = "claude"       # executable name (resolved via PATH) or full path
model     = "opus"         # --model; omit for Claude Code's own default
mode      = "delegation"   # "delegation" | "gateway"
transport = "stream"       # "stream" | "oneshot"
session   = "persistent"   # "persistent" | "ephemeral" (delegation only)
turn_timeout_secs = 900
# tools              = ["Bash", "Read"]  # --tools
# allowed_tools      = ["Bash(git *)"]   # --allowed-tools
# disallowed_tools   = ["WebFetch"]      # --disallowed-tools
# permission_mode    = "auto"            # --permission-mode
# max_budget_usd     = 1.0               # --max-budget-usd
# system_prompt_mode = "append"          # "append" | "replace"
# extra_args         = []                # passed through verbatim
```

Every key is optional. The whole section may be omitted, in which case the
defaults above apply.

| Key | Default | Effect |
|-----|---------|--------|
| `bin` | `"claude"` | Executable. A value containing a path separator is used as-is; otherwise it is looked up on `PATH`. A missing binary fails at startup. |
| `model` | unset | `--model`. Also settable with `agent-cli run --model`. |
| `mode` | `"delegation"` | Who owns the agent loop — see below. |
| `transport` | `"stream"` | `"stream"` streams token deltas; `"oneshot"` delivers the last result as a whole at the end of the turn. Both exchange JSON with Claude Code. |
| `session` | `"persistent"` | Delegation only. `"persistent"` reuses one Claude Code session; `"ephemeral"` adds `--no-session-persistence` and re-sends the transcript each turn. |
| `tools` | unset | `--tools`: the built-in tools Claude Code may use. An empty list (`[]`) means no tools at all, see [Running without tools](#running-without-tools). Ignored in gateway mode. |
| `allowed_tools` / `disallowed_tools` | unset | `--allowed-tools` / `--disallowed-tools`. |
| `permission_mode` | unset | `--permission-mode`, passed through unvalidated. |
| `turn_timeout_secs` | `900` | Per-turn wall clock. On expiry the child is killed and the turn ends with an error; the next turn starts a fresh child. |
| `max_budget_usd` | unset | `--max-budget-usd`. Recommended for unattended use. |
| `system_prompt_mode` | `"append"` | `--append-system-prompt` vs `--system-prompt` for the persona. |
| `extra_args` | `[]` | Extra flags appended verbatim at the end of the command line. |

## Delegation vs gateway

**`mode = "delegation"` (default).** Claude Code runs its own tools, applies its
own permission mode, and keeps its own session. `agent-cli` supplies the front
end and everything around it. Tool activity is reported by Claude Code *after*
it has already executed, so those blocks are never converted into agent-cli tool
calls — otherwise every command would run twice. Consequently agent-cli's
approval prompt is not involved; control permissions with `permission_mode`,
`tools`, `allowed_tools`, and `disallowed_tools`.

**`mode = "gateway"`.** Claude Code runs without tools and the backend behaves
as a plain chat endpoint. `claude -p` accepts no external tool definitions
(short of MCP), so agent-cli's own tools cannot be offered to it either: the
model will describe the tool it *would* use and stop. If you want tool
execution, use delegation mode.

### Running without tools

`mode = "gateway"` and, in delegation mode, `tools = []` pass
`--tools "" --strict-mcp-config`. The first flag turns off Claude Code's
built-in tools, the second one keeps out the MCP servers of your Claude account
and of your Claude Code settings. The `claude` that agent-cli starts then has
neither.

- An `--mcp-config` that you write into `extra_args` still counts: the tools of
  the servers named there are available, and Claude Code runs them itself.
- To keep some tools, name them in `tools` instead of leaving the list empty. The
  MCP servers of your account and settings are then loaded as usual.
- Nothing else is affected: neither other settings of this backend, nor your own
  use of `claude`, nor agent-cli's own tools and `[mcp]` servers.

## Process model

Every mode exchanges JSON lines with Claude Code in both directions:
`-p --output-format stream-json --verbose --input-format stream-json`, with
`--include-partial-messages` added for `transport = "stream"`. The prompt is one
JSON line on stdin. It is never an argument, so it does not appear in the
process list and the limit on the length of a command line does not apply to it.
(The persona is still passed as an argument, see `system_prompt_mode`.)

| mode / transport / session | Behaviour |
|---|---|
| delegation + stream + persistent | One **resident** child for the conversation. Each turn writes one JSON line to its stdin; only new messages are sent. A child that has to be started again gets your earlier prompts once more, but not the replies to them. |
| delegation + oneshot + persistent | One child per turn with `--session-id` on the first turn and `--resume` afterwards; only the new prompt is sent. |
| delegation + ephemeral (either transport) | One child per turn, `--no-session-persistence`, full transcript re-sent, tools still enabled. |
| gateway (either transport) | One child per turn, `--tools "" --strict-mcp-config`, `--no-session-persistence`, full transcript as the prompt. |

A child that serves one turn keeps its stdin open until its result has arrived.
It then has three seconds to end by itself before it is killed.

`/clear` also starts a new conversation in Claude Code: the resident child is
ended and a session to resume is forgotten. A changed system prompt (a new
persona, a compacted history) does the same.

If Claude Code no longer knows the session to resume (`No conversation found`),
the turn ends with that error, and the next turn starts a new session with the
whole conversation.

The child is killed when `agent-cli` exits or a turn times out. Only when
`agent-cli` itself is killed (`kill -9`) can it not do this.

## Supported Features

| Feature | Support | Notes |
|---------|---------|-------|
| Streaming | ✓ (`transport = "stream"`) | Token deltas; `oneshot` delivers the last result as a whole at the end of the turn |
| Tool use | ✓ in delegation mode | Executed **inside Claude Code**, not by agent-cli; none with `tools = []` |
| Thinking | ✓ (`transport = "stream"`) | Forwarded when Claude Code emits thinking blocks |
| Cost control | ✓ | `max_budget_usd`; per-turn cost is logged at debug level |
| agent-cli tool registry | ✗ | Cannot be offered to `claude -p` in either mode |
| Approval prompt | ✗ | Claude Code owns permission decisions |

## Verification

```bash
agent-cli providers          # shows the resolved claude binary
agent-cli doctor             # with kind = "claude-cli": checks binary + --version
agent-cli selftest --provider claude-cli   # a real round trip
```

`doctor` also starts `claude` the way a turn does, but does not wait for a
reply, so its `OK` says nothing about authentication or the model. `selftest`
waits for a real reply, which counts as usage.

## Known Limitations

- The `stream-json` message shapes are an implementation detail of the Claude
  Code CLI, not a stable interface. Parsing here ignores unknown message types,
  but a future release could still change what is emitted. They were checked
  with `2.1.358`.
- Gateway mode cannot use agent-cli's tools (see above).
- In delegation mode `agent-cli`'s history window management and logs describe
  only what passed through agent-cli; Claude Code's own session holds the rest.
- One user turn can cost several Claude Code turns (tool loops), so cost per
  turn is less predictable than with a raw API backend. Set `max_budget_usd`.

## Troubleshooting

| Symptom | Cause | Fix |
|---------|-------|-----|
| `Claude Code executable not found` | `claude` not on `PATH` | Install Claude Code, or set `bin` to its full path |
| `claude-cli: turn timed out` | Turn exceeded `turn_timeout_secs` | Raise the limit, or shorten the task |
| `error_max_budget_usd`, or Claude Code's own message about the budget | `--max-budget-usd` reached | Raise `max_budget_usd` |
| `claude-cli: ended without a result` / `claude-cli: child exited` | The CLI refused the invocation, or ended in the middle of a turn | Read the quoted stderr; check `extra_args` and `permission_mode` |
| `No conversation found …` | Claude Code no longer has the session | Nothing to fix: the next turn starts a new one |
| Model describes a tool but never runs it | Gateway mode, or `tools = []` | Switch to `mode = "delegation"`, or name the tools |
| MCP tools of your Claude account are missing | Gateway mode, or `tools = []` | Name the tools you need in `tools`, or the server with `--mcp-config` in `extra_args` |
| Tool ran but agent-cli never asked for approval | Expected in delegation mode | Control with `permission_mode` / `allowed_tools` |
