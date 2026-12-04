# Codex Code Backend

This backend drives the locally installed **Codex CLI** (`codex`) as an
`agent-cli` provider. `agent-cli` spawns `codex exec` once per turn, feeds it
the turn's prompt, and maps its JSONL output onto the usual `ProviderEvent`
stream — so the REPL, personas, peer IPC, conversation logging, and custom
slash commands wrap around Codex.

It has no API key of its own: it inherits whatever authentication Codex
already has on the machine (e.g. a ChatGPT login).

> Not to be confused with the [`codex` backend](./codex.md), which is a direct
> HTTPS client for the OpenAI Chat Completions API and never executes the
> Codex CLI.

## Prerequisites

- Codex CLI installed and on `PATH` (or `bin` pointed at it)
- Codex already authenticated (`codex login status` shows "Logged in")

Verified against Codex CLI `0.166.0`. The sandbox default assumes the CLI's
own default is read-only, which is why this backend defaults to
`workspace-write`.

## Configuration

```toml
[provider]
kind = "codex-cli"

[provider.codex-cli]
bin       = "codex"        # executable name (resolved via PATH) or full path
model     = "gpt-5.6-terra"  # -m / thread param; omit for Codex's own default
app_server = false         # true: JSON wire to a resident codex app-server
# transport = "items"       # "items" (--json) | "oneshot" | "app-server"
session   = "persistent"   # "persistent" | "ephemeral"
sandbox   = "workspace-write"  # -s / thread param: read-only | workspace-write | danger-full-access
turn_timeout_secs = 900
# add_dir                        = []  # --add-dir, repeated per entry (exec mode only)
# approval_policy                = "never"  # -c approval_policy=... / thread param
# bypass_sandbox_and_approvals   = false    # --dangerously-bypass-approvals-and-sandbox (exec mode only)
# skip_git_repo_check            = true     # --skip-git-repo-check (exec mode only)
# extra_args                     = []       # passed through verbatim (exec mode only)
```

Every key is optional. The whole section may be omitted, in which case the
defaults above apply.

### App-server mode (`app_server = true`)

Setting `app_server = true` (or the equivalent `transport = "app-server"`)
swaps the per-turn `codex exec` spawn for one **resident**
`codex app-server --listen stdio://` child that speaks JSON (JSON-RPC 2.0 over
stdio). agent-cli sends `initialize` once per link, then per turn
`thread/start` (first turn or `session = "ephemeral"`) / `thread/resume`
(persistent session) followed by `turn/start`, and maps the server's
notifications onto the event stream — including token-grain text deltas
(`item/agentMessage/delta`), which the exec wire does not provide.

Config mapping in this mode: `sandbox`, `model`, and `approval_policy` ride
the `thread/start` params; `session` picks `thread/resume` vs. a fresh thread;
`turn_timeout_secs` is the per-turn inactivity deadline of the resident child.
The exec-only knobs (`transport` values other than `app-server` itself,
`add_dir`, `skip_git_repo_check`, `bypass_sandbox_and_approvals`,
`extra_args`) have **no counterpart in the JSON protocol** — a section that
sets them alongside `app_server = true` is rejected at startup with a conflict
error listing the offending keys. Drop them to run the JSON wire.

| Key | Default | Effect |
|-----|---------|--------|
| `bin` | `"codex"` | Executable. A value containing a path separator is used as-is; otherwise it is looked up on `PATH`. A missing binary fails at startup. |
| `model` | unset | `-m`. Also settable with `agent-cli run --model`. Omit to use Codex's own default (its `~/.codex/config.toml`). |
| `app_server` | `false` | `true` selects the JSON wire (see the section above): one resident `codex app-server` child, token-grain streaming. Equivalent to `transport = "app-server"`. Conflicts with the exec-only knobs. |
| `transport` | `"items"` | `"items"` streams `--json` items as they happen (turn-grain, not token-grain); `"oneshot"` buffers the whole turn and yields the final reply once, read back from the `-o/--output-last-message` file, which is deleted after the turn; `"app-server"` is the JSON wire (same as `app_server = true`). |
| `session` | `"persistent"` | `"persistent"` opens a thread on the first turn and resumes it (`codex exec resume <thread_id>`) afterwards; `"ephemeral"` adds `--ephemeral` every turn so Codex persists no session files and each conversation stands alone. |
| `sandbox` | `"workspace-write"` | `-s`. Codex's own default is `read-only`, which would block the tools delegation needs, so the backend overrides it. |
| `add_dir` | `[]` | `--add-dir`, one flag per entry: additional directories Codex may write. |
| `approval_policy` | unset | `-c approval_policy=...`. |
| `bypass_sandbox_and_approvals` | `false` | `--dangerously-bypass-approvals-and-sandbox`. |
| `skip_git_repo_check` | `true` | `--skip-git-repo-check`: without it Codex refuses to run outside a trusted git directory. Set `false` to honour Codex's own trust gate. |
| `turn_timeout_secs` | `900` | Per-turn wall clock. On expiry the child is killed, the recorded thread is discarded, and the turn ends with an error; the next turn starts a fresh thread. |
| `extra_args` | `[]` | Extra flags appended verbatim. |

## Delegation only

Codex runs its own tools inside its own sandbox. Its `command_execution` items
arrive **already executed**, so they are never converted into agent-cli tool
calls — the backend reports `tool_use = false` — and agent-cli's approval
prompt is not involved. Control what Codex may do with `sandbox`, `add_dir`,
`approval_policy`, `bypass_sandbox_and_approvals`, and `skip_git_repo_check`.

Consequently there is **no gateway mode**: `claude -p`'s `--tools ""` has no
Codex counterpart — `codex exec` runs its own agent and accepts no external
tool list, so agent-cli's tools cannot be offered to it.

## Process model

Exec mode (`app_server` unset/false): every turn is one `codex exec` spawn;
there is **no resident child**. The prompt rides stdin (the `-` marker) in the
`items` transport and the argv tail in `oneshot`; either way the pipe is closed
once written, because a held-open stdin keeps the run waiting for a prompt that
never completes.

| transport / session | Behaviour |
|---|---|
| `items` + `persistent` | First turn: `codex exec --json ... -`, whose `thread.started` line pins the thread id. Later turns: `codex exec --json ... resume <thread_id> -`, sending only the user turns Codex has not seen — the transcript is never re-sent, Codex holds the history. |
| `items` + `ephemeral` | `codex exec --json ... --ephemeral -` every turn; the conversation is flattened and re-sent each time; nothing persists. |
| `oneshot` (either session) | One child per turn, the whole turn buffered, the reply read back from the `-o` file; sessionless by design — no thread id is ever seen. |
| `app-server` | One **resident** `codex app-server --listen stdio://` child spawned lazily on the first turn, shared by every turn. `initialize` opens the link; each turn is `thread/start` / `thread/resume` + `turn/start` with notifications streamed back. Text arrives token-grain (`item/agentMessage/delta`). The child is killed when `agent-cli` exits; a turn whose `turn/start` wait cannot be resolved — a deadline with no matched answer (timeout / dead stream / out-of-order reply) or a mid-turn read failure — kills and reopens it. A **matched** JSON-RPC refusal keeps the link. |

The child is killed when `agent-cli` exits or a turn times out, so no orphan
process is left behind.

### Recovering a lost thread

A resume leg whose thread no longer exists (Codex: `no rollout found for
thread id ... (code -32600)`) clears the recorded thread id: the surfaced
error still says what happened, and the **next turn** re-enters fresh. A
codex-side failure that does not match that signature (a bad model, the trust
gate) never discards a perfectly good thread.

## Supported Features

| Feature | Support | Notes |
|---------|---------|-------|
| Streaming | ✓ (`transport = "items"`) | Exec mode: item-granular, text arrives **whole per completed item**, not token deltas; `oneshot` delivers the reply at end of turn. **`app-server` streams token-grain** text (`item/agentMessage/delta`) — the closest to claude-cli's streaming. |
| Tool use | ✗ as agent-cli tools | Tools are Codex's own, executed inside it; agent-cli's registry cannot be handed to the child (no `--tools ""` counterpart) |
| Thinking | ✗ | Not surfaced by the probed CLI |
| Approval prompt | ✗ | Codex owns permission decisions; control with `sandbox`/`approval_policy`/`bypass_sandbox_and_approvals` |
| agent-cli tool registry | ✗ | Cannot be offered to the child |

The one knob that differs in meaning from claude-cli's `system_prompt_mode`:
**there is no system-prompt flag** on the probed CLI, so the persona rides the
turn payload (the system text is prepended to the prompt of a fresh leg, and
a persona change re-enters through a fresh conversation).

## Verification

```bash
agent-cli providers          # shows the resolved codex binary
agent-cli doctor             # with kind = "codex-cli": checks binary + --version
agent-cli selftest --provider codex-cli
```

## Known Limitations

- The JSONL event shapes (`thread.started` / `turn.started` / `item.*` /
  `turn.failed` / `turn.completed`) are an implementation detail of the Codex
  CLI, not a stable interface. Parsing ignores unknown line types and
  unparsable lines, but a future release could still change what is emitted.
  Pinned observations are from `0.166.0`.
- Turn granularity is the item, not the token: long replies appear at the
  moment their item completes, so the display reads calmer than
  token-streamed backends.
- In delegation mode agent-cli's history window management and logs describe
  only what passed through agent-cli; Codex's own thread holds the rest (and
  replays it against the model on every resume, which is Codex-side cost).
- Usage figures (`turn.completed`'s `usage`) are parsed for tokens-observed
  accounting, not surfaced to the REPL.

## Troubleshooting

| Symptom | Cause | Fix |
|---------|-------|-----|
| `Codex CLI executable not found` | `codex` not on `PATH` | Install the Codex CLI, or set `bin` to its full path |
| `codex-cli: turn timed out` | Turn exceeded `turn_timeout_secs` | Raise the limit, or shorten the task |
| `codex-cli: ended without a result` | The CLI refused the invocation, or the turn failed mid-stream | Read the quoted stderr tail; check the model name and `extra_args` |
| `no rollout found for thread id ...` | The recorded thread was lost (deleted sessions, `--ephemeral`) | Nothing to fix: the next turn re-enters fresh automatically |
| `app_server = true conflicts with exec-only config: ...` | Exec-only knobs (`add_dir`, `extra_args`, …) set alongside the JSON wire | Drop the listed keys: the resident server's protocol has no counterparts for them |
| `app-server link lost mid-turn` / `sent an unparsable line` | The resident server died or its JSON stream got corrupt | Nothing to fix: the next turn respawns the clean server and re-enters |
| `writing is blocked by read-only sandbox` | `sandbox = "read-only"` (Codex's own default) | Set `sandbox = "workspace-write"` |
| `Not inside a trusted directory` | `skip_git_repo_check = false` and the working directory is not trusted | Trust the directory (`codex`), or set `skip_git_repo_check = true` |
