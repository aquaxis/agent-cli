# Codex Code Backend

This backend drives the locally installed **Codex CLI** (`codex`) as an
`agent-cli` provider. By default `agent-cli` keeps one `codex app-server` child
running, exchanges JSON with it in both directions, and maps its messages onto
the usual `ProviderEvent` stream — so the REPL, personas, peer IPC, conversation
logging, and custom slash commands wrap around Codex. Codex marks its app-server
as experimental; `transport = "items"` is the way back to one `codex exec` per
turn.

It has no API key of its own: it inherits whatever authentication Codex
already has on the machine (e.g. a ChatGPT login).

> Not to be confused with the [`codex` backend](./codex.md), which is a direct
> HTTPS client for the OpenAI Chat Completions API and never executes the
> Codex CLI.

## Prerequisites

- Codex CLI installed and on `PATH` (or `bin` pointed at it)
- Codex already authenticated (`codex login status` shows "Logged in")

Checked with codex-cli `0.167.0`. The sandbox default assumes the CLI's own
default is read-only, which is why this backend defaults to `workspace-write`.

## Configuration

```toml
[provider]
kind = "codex-cli"

[provider.codex-cli]
bin       = "codex"        # executable name (resolved via PATH) or full path
model     = "gpt-5.6-terra"  # omit for Codex's own default
transport = "app-server"   # "app-server" | "items" | "oneshot"
session   = "persistent"   # "persistent" | "ephemeral"
sandbox   = "workspace-write"  # read-only | workspace-write | danger-full-access
turn_timeout_secs = 900
# add_dir                        = []       # further directories Codex may write to
# agent_tools                    = ["send_to", "list_agents", "stop_agent"]  # tools of agent-cli
# approval_policy                = "never"  # requests for approval are refused
# bypass_sandbox_and_approvals   = false    # no sandbox and no approvals (dangerous)
# skip_git_repo_check            = true     # false needs "items" or "oneshot"
# extra_args                     = []       # see "How the settings reach Codex"
```

Every key is optional. The whole section may be omitted, in which case the
defaults above apply.

| Key | Default | Effect |
|-----|---------|--------|
| `bin` | `"codex"` | Executable. A value containing a path separator is used as-is; otherwise it is looked up on `PATH`. A missing binary fails at startup. |
| `model` | unset | The model. Also settable with `agent-cli run --model`. Omit to use Codex's own default (its `~/.codex/config.toml`). |
| `transport` | `"app-server"` | How agent-cli talks to Codex — see [Transports](#transports). |
| `app_server` | unset | Older spelling of the transport. `true` means `transport = "app-server"` and is an error next to another transport. `false`, written out without a `transport`, means `"items"`. |
| `session` | `"persistent"` | `"persistent"` opens a Codex thread on the first turn and resumes it afterwards; `"ephemeral"` starts a new thread every turn, which Codex does not keep, and re-sends the conversation. `"oneshot"` re-sends it in either case. |
| `sandbox` | `"workspace-write"` | Codex's own default is `read-only`, which would block the tools delegation needs, so the backend overrides it. |
| `add_dir` | `[]` | Additional directories Codex may write to. |
| `agent_tools` | `["send_to", "list_agents", "stop_agent"]` in the interactive start, otherwise none; none with `"items"` and `"oneshot"` | The tools of agent-cli that Codex may call, see [Tools of agent-cli](#tools-of-agent-cli). |
| `approval_policy` | unset (`never`) | When Codex asks for approval. Whatever it asks for is refused — see [Approvals](#approvals). Passed through unvalidated. |
| `bypass_sandbox_and_approvals` | `false` | No sandbox and no approvals (dangerous). Overrides `sandbox` and `approval_policy`. |
| `skip_git_repo_check` | `true` | Lets Codex run outside a trusted git directory. `false` honours Codex's own trust gate, which only `codex exec` has. |
| `turn_timeout_secs` | `900` | Limit for the whole turn; output does not extend it. It stands still while a call of an agent-cli tool is open. On expiry the child is ended, the recorded thread is discarded, and the turn ends with an error; the next turn starts a fresh thread. |
| `extra_args` | `[]` | Extra flags appended verbatim. The app-server takes only some of them — see below. |

### Transports

| `transport` | Sent to Codex | Received | Reply shown |
|---|---|---|---|
| `"app-server"` (default) | JSON-RPC | JSON-RPC | token by token |
| `"items"` | text on stdin of `codex exec --json` | JSON lines | every message, each as a whole when it is complete |
| `"oneshot"` | as `"items"` | as `"items"` | only the last message, once, after the run has succeeded |

`codex exec` has no JSON input, so the app-server is the only way to exchange
JSON in both directions. **Codex marks it as experimental.** If your Codex has no
usable app-server, or you do not want to depend on it, go back to `codex exec`:

```toml
[provider.codex-cli]
transport = "items"
```

agent-cli never changes the transport because of a failure. When the app-server
cannot be started, or does not know a request, the turn ends with an error that
names this way back.

### How the settings reach Codex

| Setting | app-server | `items` and `oneshot` |
|---|---|---|
| `model` | `model` | `-m` |
| `sandbox` | `sandbox` | `-s` |
| `add_dir` | `runtimeWorkspaceRoots`, next to the working directory; relative paths start from there. An experimental field of the protocol | `--add-dir`, one flag per entry |
| `agent_tools` | `dynamicTools`, an experimental field of the protocol | **no counterpart**; a list that is not empty is an error |
| `approval_policy` | `approvalPolicy`; `never` when unset | `-c approval_policy=...`; no flag when unset, `codex exec` itself runs with `never`, except with `approvals_reviewer = "auto_review"` in the Codex configuration |
| `bypass_sandbox_and_approvals = true` | sandbox `danger-full-access` and approval policy `never` | `--dangerously-bypass-approvals-and-sandbox` |
| `skip_git_repo_check = true` | nothing to send: the app-server has no such check | `--skip-git-repo-check` |
| `skip_git_repo_check = false` | **no counterpart** | flag left out |
| `extra_args` | `-c`/`--config`, `--enable`, `--disable` and `--strict-config` only; for any other argument there is **no counterpart** | verbatim |
| `session = "ephemeral"` | `ephemeral` | `--ephemeral` |

The experimental part of the protocol is asked for only when `add_dir` is set or
tools of agent-cli are offered.

A setting without a counterpart in the app-server is never dropped silently:

- With neither `transport` nor `app_server` written, it selects `items`. A
  warning at startup names the setting. Write `transport = "items"` to keep this
  without the warning.
- With `transport = "app-server"` or `app_server = true` written, it is an error
  at startup that names the setting.

### Approvals

The approval policy is `never` unless `approval_policy` sets another one (or
`extra_args` does, with `-c approval_policy=...`). Codex then does not ask, and
works within its sandbox.

This also holds if your Codex configuration sets `approvals_reviewer =
"auto_review"`: the reviewer is only asked when Codex may ask. `codex exec` took
the setting into account by itself; over the app-server write
`approval_policy = "on-request"` to have it used.

With another policy Codex can ask, but nobody can answer it here. Over the
app-server every request from Codex — approval of a command or of a file change,
more permissions, a question to the user or from an MCP server — is refused at
once and shown in the output, for example:

```text
[codex-cli] refused: codex asked for approval of a command: cargo publish
```

`approval_policy = "on-failure"` is sent to the app-server as `on-request`, with
a warning at startup, because its protocol no longer has that value.

## Delegation only

Codex runs its own tools inside its own sandbox. Its `command_execution` items
arrive **already executed**, so they are never converted into agent-cli tool
calls, and agent-cli's approval prompt is not involved. Control what Codex may do with `sandbox`, `add_dir`,
`approval_policy`, `bypass_sandbox_and_approvals`, and `skip_git_repo_check`.

Consequently there is **no gateway mode**: `claude -p`'s `--tools ""` has no
Codex counterpart, so Codex always keeps its own tools.

## Tools of agent-cli

Over the app-server Codex can call tools of agent-cli, in the interactive start `send_to`,
`list_agents` and `stop_agent`, so that the model reaches your other agents.
`agent_tools` changes the list:

```toml
[provider.codex-cli]
agent_tools = ["send_to", "list_agents", "stop_agent", "mcp"]
```

**Without `agent_tools` this holds only in the interactive start on a terminal.**
`run` with piped input, `one-shot`, `serve` and detached agents offer nothing
until you write the key: a piped script would lose its next line as the answer to
a question, and `serve` and `one-shot` would run the calls without a question. A
group of `serve` agents needs the key to reach each other through the model.

`"mcp"` stands for all tools of agent-cli's `[mcp]` servers, `"all"` for every
tool, `[]` for none. The values are described in
[`doc/tools.md`](../tools.md#tools-of-agent-cli-in-claude-code-and-codex). In short:

- agent-cli runs these calls itself, under its `[permissions]` and its approval.
  Interactively you are asked at the prompt; with piped input the next line is the
  answer; `serve` and `one-shot` run what no deny rule stops. The last two matter
  only if you wrote the key.
- Codex waits for the result and goes on with the same turn. The time limit of the
  turn stands still meanwhile.
- Codex's own tools, `sandbox` and `approval_policy` work as before, and what Codex
  asks for is still refused.

### These tools run outside Codex's sandbox

The sandbox restricts Codex's own commands, not agent-cli. If you name `bash`,
`monitor`, `write`, `edit`, `webfetch`, `read`, `glob` or `grep`, also with
`"all"`, only `[permissions]` and your approval limit them, even with
`sandbox = "read-only"`. A warning at startup lists the tools concerned, unless
the sandbox is off anyway. The tools of `[mcp]` servers run outside the sandbox as
well, without this warning.

`send_to` leaves a smaller gap: with it a read-only Codex can ask **another agent
with more rights** to act. In the interactive start, where it is offered by
default, you are asked before the message is sent. A `serve` or `one-shot` agent
sends it without a question, but only if you wrote `send_to` into `agent_tools`. To
close the gap everywhere, write one of these:

```toml
[permissions]
deny = ["send_to"]

[provider.codex-cli]
agent_tools = []
```

### Particular to Codex

- `transport = "items"` and `"oneshot"` offer no tools, because `codex exec` cannot
  call them. A list written next to one of them is an error at startup, also when
  another setting has selected `items`. Leave `agent_tools` out there, or set it to
  `[]`.
- Codex keeps the list with its thread. A changed list starts a new thread with the
  whole conversation so far, as a changed system prompt does.
- Sub-agents that Codex starts itself do not have these tools.
- Codex sees a tool `mcp__gh__issue` as `gh__issue`, because it reserves names that
  begin with `mcp__`. In `agent_tools` and `[permissions]` write the full name.
- A tool whose name is longer than 128 characters, or has other characters than
  letters, digits, `_` and `-`, is left out with a warning.

**The way back is `agent_tools = []`.** Codex marks the interface for these tools
as experimental, so a later version could change it. With an empty list agent-cli
does not use it.

## Process model

| transport / session | Behaviour |
|---|---|
| `app-server` | One **resident** `codex app-server --listen stdio://` child, started on the first turn and shared by all of them. `initialize` opens the connection; each turn is `thread/start` (first turn) or `thread/resume` (later turns), then `turn/start`. Only the user turns Codex has not seen are sent. With `session = "ephemeral"` every turn is a new `thread/start` with the whole conversation. |
| `items` + `persistent` | One child per turn. First turn: `codex exec --json ... -`, whose `thread.started` line gives the thread id. Later turns: `codex exec --json ... resume <thread_id> -`, sending only the user turns Codex has not seen. |
| `items` + `ephemeral` | `codex exec --json ... --ephemeral -` every turn; the conversation is flattened and re-sent each time. |
| `oneshot` (either session) | The same command, one child per turn. No thread is resumed: the conversation is re-sent each time. |

In no mode is the prompt an argument, so it does not appear in the process list.
`codex exec` gets it on stdin (the `-` marker), and the pipe is closed once it is
written.

**The end of a turn.** Over the app-server a turn ends when Codex reports the end
of that very turn; messages about other turns and threads are ignored, and an
error that Codex retries does not fail the turn. With `items` and `oneshot` it
ends when the child does.

**Cancelling.** Over the app-server the turn is stopped in Codex
(`turn/interrupt`). If its end does not come within five seconds, the child is
ended; the next turn starts a new one. With `items` and `oneshot` the child is
killed.

**`/clear`** also starts a new conversation in Codex: the resident child is ended
and the thread is forgotten. A changed system prompt (a new persona, a compacted
history) or another list of offered tools starts a new thread as well.

Several messages of one turn are separated by a blank line.

**Exit.** The child is killed when `agent-cli` exits. Only when `agent-cli` itself
is killed (`kill -9`) can it not do this.

> A shell command that Codex is running at that moment may outlive a cancel or
> the end of `agent-cli`: it is a process of Codex, which agent-cli does not
> know. Check for it, for example with `ps`, if you stopped something long.

### Recovering a lost thread

When the thread to resume no longer exists (Codex: `no rollout found for thread
id ...` or `thread not found: ...`), the recorded thread id is cleared. The turn
ends with the error, and the **next turn** starts a new thread with the whole
conversation. When only the app-server child is gone, the thread is kept, and a
new child resumes it.

## Supported Features

| Feature | Support | Notes |
|---------|---------|-------|
| Streaming | ✓ (`app-server`, `items`) | `app-server`: token by token. `items`: each message as a whole when it is complete. `oneshot`: only the last message, at the end of the turn |
| Tool use | ✓ | Codex's own tools, executed inside it, not by agent-cli |
| Thinking | ✗ | Not passed on |
| Approval prompt | ✓ for the tools of agent-cli | For its own tools Codex owns permission decisions, and what it asks for is refused; control with `sandbox`/`approval_policy`/`bypass_sandbox_and_approvals` |
| Tools of agent-cli | ✓ (`app-server`) | Those named in `agent_tools`, run by agent-cli; without the key three in the interactive start |

The one knob that differs in meaning from claude-cli's `system_prompt_mode`:
**there is no system-prompt setting** here, so the persona is put in front of the
first prompt of a conversation, and a changed persona starts a new one.

## Verification

```bash
agent-cli providers          # shows the resolved codex binary
agent-cli doctor             # with kind = "codex-cli": checks binary + --version
# a real round trip, in a checkout of the source:
cargo test --test selftest -- --provider codex-cli
```

`doctor` also starts `codex` the way a turn does — over the app-server up to the
answer to `initialize` — but does not wait for a reply, so its `OK` says nothing
about authentication or the model. The [smoke test](../usage.md#smoke-test) waits for a real reply, which
counts as usage.

## Known Limitations

- The app-server is marked experimental by Codex, and the JSON lines of
  `codex exec` are an implementation detail of the CLI. Unknown message types are
  ignored, but a future release could still change what is exchanged. Both were
  checked with codex-cli `0.167.0`.
- The tools of agent-cli rest on a part of the app-server that is experimental
  even within it. `agent_tools = []` does without it.
- A shell command that Codex is running may outlive a cancel or the end of
  `agent-cli` (see [Process model](#process-model)).
- Codex records the threads of the app-server like those of its editor
  extension, not like those of `codex exec`, so they can appear in the list of
  `codex resume`.
- Codex refuses a prompt of more than 1,048,576 characters. When the conversation
  is re-sent as a whole, every later turn is then refused as well; `/clear`
  starts over.
- With `items` the reply does not grow token by token: each message appears when
  it is complete.
- In delegation mode agent-cli's history window management and logs describe
  only what passed through agent-cli; Codex's own thread holds the rest (and
  replays it against the model on every resume, which is Codex-side cost).
- The token usage that Codex reports is not read or shown.

## Troubleshooting

| Symptom | Cause | Fix |
|---------|-------|-----|
| `Codex CLI executable not found` | `codex` not on `PATH` | Install the Codex CLI, or set `bin` to its full path |
| `codex-cli: turn timed out` | Turn exceeded `turn_timeout_secs` | Raise the limit, or shorten the task |
| `the codex app-server could not be started` / `codex-cli: this codex does not know ...` | This version of Codex has no app-server, or another one | Update Codex, or set `transport = "items"` |
| `codex-cli: ended without a result` | `items` or `oneshot`: `codex exec` ended with an error | Read the quoted stderr; check the model name and `extra_args` |
| `codex-cli: no reply` | `oneshot`: the run succeeded without a message | Ask again, or use another transport to see what Codex does |
| `no rollout found for thread id ...` / `thread not found: ...` | The recorded thread was lost (deleted sessions) | Nothing to fix: the next turn starts a new thread |
| `the app-server wire (...) conflicts with: ...` | A setting only `codex exec` can carry out (`skip_git_repo_check = false`, some `extra_args`) next to a written app-server | Remove the named setting, or set `transport = "items"` and remove `app_server = true` |
| `transport = "..." conflicts with app_server = true` | The two contradict each other | Remove one of them |
| `agent_tools conflicts with transport = "..."` | `codex exec` cannot call the tools of agent-cli | Remove `agent_tools`, or change the setting the message names |
| `agent-cli runs ... itself, outside codex's sandbox` at startup | `agent_tools` names tools that Codex's sandbox would restrict | Remove them, or restrict them with `[permissions]` |
| `"..." is no tool of this agent and is not offered` | A name in `agent_tools` that `[tools] enabled`, the persona or `[mcp]` does not provide | Correct the name, or enable the tool |
| An error at the start of a turn that names `agent_tools = []` | Codex refused to start the thread, perhaps because of the offered tools | Set `agent_tools = []` |
| `[codex-cli] refused: codex asked for a tool of agent-cli` | Codex called a tool that is not offered, or outside the running turn | Nothing to fix; name the tool in `agent_tools` if Codex should have it |
| Warning `using transport = "items"` at startup | A setting the app-server has no counterpart for | Write `transport = "items"` to keep it, or remove the setting |
| `app-server link lost mid-turn` / `sent an unparsable line` | The resident child died or its JSON stream got corrupt | Nothing to fix: the next turn starts a new child |
| `[codex-cli] refused: codex asked for ...` | `approval_policy` lets Codex ask, and nobody can answer | Leave `approval_policy` unset, or widen `sandbox` / `add_dir` |
| `writing is blocked by read-only sandbox` | `sandbox = "read-only"` (Codex's own default) | Set `sandbox = "workspace-write"` |
| `Not inside a trusted directory` | `skip_git_repo_check = false` and the working directory is not trusted | Trust the directory (`codex`), or leave `skip_git_repo_check` at `true` |
