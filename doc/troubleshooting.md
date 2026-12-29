# Troubleshooting (`troubleshooting.md`)

The first command to try when something goes wrong is `agent-cli doctor`. With a checkout of the source, `cargo test --test selftest` tests more: a real answer of the provider, the `bash` tool and a child agent (see [Smoke test](usage.md#smoke-test)).

## API Key Issues

### Exiting immediately with `env var ANTHROPIC_API_KEY not set`

- The environment variable specified by `api_key_env` in your config is not set.
- Run `export ANTHROPIC_API_KEY=...` and try again. Without a key you can use the installed Claude Code: `kind = "claude-cli"`.
- If using `direnv`, check that `.envrc` has been `direnv allow`ed.
- The message names the variable of the selected backend. With `coralbricks` it is `CORALBRICKS_API_KEY`, while the documents of that service say `CORAL_API_KEY`: set the first, or `api_key_env = "CORAL_API_KEY"` in `[provider.coralbricks]`. With `codex`, `strata`, `maya`, `coralbricks` and `llama.cpp` an empty variable counts as not set. If the server needs no key, remove `api_key_env`.
- A section of your own (`[provider.<name>]` with `api`) behaves the same on the `"anthropic"` wire — `api_key_env` is required there, and the start fails with the variable named; see [Config File Issues](#config-file-issues).

### Getting `HTTP 401: ...` responses

- The API key may be expired, invalid, or from a different account.
- Reproduce with `agent-cli doctor` in the `provider conn` step.
- Verify the key's validity in the provider's console.

### Getting `HTTP 400 Bad Request` + `Your credit balance is too low ...` (Claude)

When using the Anthropic Claude backend, you may see a multi-line message like this:

```
[error] provider error (claude): HTTP 400 Bad Request
  request_id : req_011Caekm33...
  config     : /home/user/.config/agent-cli/config.toml
  api_key_env: ANTHROPIC_API_KEY (sk-a...nQAA)
  detail     : {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."},...}
  hint       : Your Anthropic account credit balance is too low. Check or purchase credits at https://console.anthropic.com/settings/billing, or set a different account's API key in the environment variable pointed to by `api_key_env`.
```

- **The direct cause is insufficient account credit** (HTTP 400 + `invalid_request_error` response pattern). API key authentication itself succeeded (an invalid key would return HTTP 401).
- Workarounds:
  1. Visit https://console.anthropic.com/settings/billing to purchase credits or enable auto-recharge.
  2. Or set a different account's API key in the environment variable referenced by `api_key_env`.
  3. As a temporary workaround, switch to `provider.kind = "ollama"` or another backend (edit the config file and restart `agent-cli`).
- The `config` line shown is the **resolved path of the actually loaded config file**. If you're unsure whether `~/.local/config/...` or `~/.config/...` is being used, check with `agent-cli config path`.
- The `(sk-a...nQAA)` shown on the `api_key_env` line is a masked version showing the first 4 and last 4 characters of the environment variable value. If it doesn't match the key you expect, a different key is being passed.

### Getting `HTTP 429: ...` responses

- Rate limiting. Check whether you're sending a large number of requests in a short time.
- `insufficient_credits` in the `detail` line (`coralbricks`) means that the prepaid credit is used up. Waiting does not help then; the hint says so.

### Not sure which config file is being used

- `agent-cli config path` prints **every layer**, lowest priority first.
  Configuration is layered: `$XDG_CONFIG_HOME/agent-cli/config.toml` (or
  `~/.config/agent-cli/config.toml`) is the base, and `./.agent-cli/config.toml`
  in the current directory overlays it key by key. `--config <path>` (or
  `AGENT_CLI_CONFIG`) replaces the chain entirely, and is repeatable.
- `agent-cli doctor` prints the same chain and marks any layer that is absent.
- Provider HTTP error messages also include the resolved `config` line, so you can cross-check with `agent-cli config path` output to catch unexpected file usage.

### A config value is not what the file I edited says

Almost always a value coming from the *other* layer.

- Run `agent-cli doctor` and read the chain. The **last** line wins for any key
  it sets; keys it does not mention fall through to the base.
- Tables merge recursively, so a project file setting `[provider] kind` leaves
  your `[ui]` and `[provider.claude]` alone. Arrays are **replaced**, so
  `[tools] enabled` in a project file is the whole tool set, not an addition.
- The exception is `[permissions] deny` / `allow`, which **union**: a project
  file adds to your machine-wide rules and cannot remove them. If a deny rule
  you cannot find is firing, it is in the base layer — `/permissions` names the
  rule.
- If you want one file and nothing else, use `--config <path>`; a single
  occurrence replaces the chain.

### Getting `toml parse error: duplicate field 'bash' in 'tools'` at startup

Only versions before v0.22.0 stop with this error; later ones load such files
(see **Update** below).

One configuration key is arriving under **both** of its spellings, and serde
refuses the table that carries both. Two spellings of one key exist: the legacy
`[tools.shell]` (now `[tools.bash]`) and `defaultMode` (now `default_mode`).
Since v0.20.0 the two configuration files are merged key by key, so a
user-level file with `[tools.bash]` and a project-local `.agent-cli/config.toml`
with `[tools.shell]` — or the reverse — deserialize as one table holding both,
and the process exits before anything runs. Every command that loads the
configuration fails the same way, `doctor` included; only `agent-cli config
path` (which does not deserialize) still prints the chain, and `agent-cli
update` (which does not load it) still runs.

1. Run `agent-cli config path` — it prints every layer, lowest priority first.
2. Search the named files for the legacy spellings (`tools.shell`,
   `defaultMode`) and any file carrying both spellings of one key.
3. Pick a remedy:

- **Rename the legacy spelling to the canonical one** in the offending file
  (`[tools.shell]` → `[tools.bash]`). The chain then loads with every setting
  intact — the merge already gives the overlay's values precedence for
  same-named keys.
- **Bypass the overlay**: `agent-cli --config <user file> run` runs clean, at
  the cost of the overlay entirely — its `[permissions]`, `[runtime]` and
  `[tools]` are not in effect.
- **Update**: `agent-cli update` works even on a broken directory. From
  v0.22.0 such a configuration loads: the project overlay overrides the
  user-level file whatever spelling either used, and each rename is reported
  at load, e.g. `renamed legacy key [tools.shell] → [tools.bash] in
  <file>`.

### A tool call was refused with `denied by permission rule`

Working as configured — the message names the rule that refused it.

- `/permissions` in the REPL lists the config layers and the merged rules; it does
  not say which file a rule came from. Rules are read at startup; a change takes a restart.
- A `deny` outranks a matching `allow`, `default_mode`, **and**
  `auto_approve_tools` / `/auto on`. That is deliberate: a deny list a flag can
  switch off is not a deny list. To let the call through, remove or narrow the
  deny rule — there is no flag that overrides it.
- Remember `deny` unions across layers, so removing it from the project file is
  not enough if the user-level file also has it.

### A permission rule is not firing

- **Check the tool name.** Names are matched case-insensitively and ignoring
  `_`, so `Bash`, `bash` and `BASH` are the same tool — but a name agent-cli
  does not have (Claude Code's `MultiEdit`, say) matches nothing. That produces
  a startup warning; `/permissions` and `agent-cli doctor` repeat it.
- **No `*` in the tool name.** `*` and `mcp__*` match no tool, in a `deny` as in
  an `allow`, and give the same warning. Name each tool, an MCP tool as
  `mcp__<server>__<tool>`; the name of an MCP tool is not checked.
- **Check what the tool is gated on.** Each tool has exactly one argument a
  pattern is matched against. `glob` and `grep` are gated on `path`, never on
  their search `pattern`; `webfetch` on the URL's host. `websearch`,
  `list_agents`, `spawn` and the MCP tools have no gated argument at all, so
  only a bare `tool` rule applies — a pattern written against one is reported as
  a warning because it can never match. The table is in
  [`doc/config.md` §12](config.md#12-permissions-allow-and-deny-rules).
- **Check the pattern shape.** `bash(git:*)` matches the command's *leading
  words*, so it matches `git status` but not `github-cli x`. Only `bash` and
  `monitor` have this form. Anything else is a glob over the whole argument. A
  `webfetch` rule with a path or a scheme, or with a port after `domain:`, never
  matches and gives a warning: write `webfetch(domain:github.com)`.
- **Check the directory of a path rule.** A relative pattern means the working
  directory: `read(.env*)` does not cover `sub/.env`, `read(**/.env*)` does. An
  `allow` with a relative pattern covers neither the same file written as an
  absolute path nor a path that leaves the directory with `..`.
- **`!<command>` is never gated.** It is your own typing, not a tool call the
  model asked for. `[permissions] deny = ["bash(rm:*)"]` stops the model and
  leaves `!rm` alone; use `[shell] enabled = false` to turn `!` off.
- **The tools of Claude Code and Codex are out of reach.** With `claude-cli`
  they run inside Claude Code: use that backend's own `permission_mode` /
  `tools` / `allowed_tools` / `disallowed_tools`. With `codex-cli` they run inside Codex:
  use its `sandbox` / `add_dir` / `approval_policy`. The rules do apply to the
  tools of agent-cli that these programs call (`agent_tools`).
- **A rule is not a sandbox.** Only the leading words of a command are
  inspected, so `bash(rm:*)` does not stop `/bin/rm`, `sh -c rm`,
  `cd x && rm -rf .`, or a script that calls `rm`. If you need a boundary that
  holds against something actively working around it, use a container.

### A detached agent behaves differently from the one that spawned it

A detached child inherits its parent's **whole** config chain, one `--config`
per layer, so it should not. If it does:

- Compare `agent-cli doctor` against the child's `/proc/<pid>/cmdline` — every
  layer the parent resolved should appear there in the same order.
- A child spawned from a session started with a single `--config` inherits only
  that file, by design: one `--config` means that file alone.

## Ollama / llama.cpp Issues

### `provider conn : FAIL (...)` in `doctor` output

- `FAIL: …` stands on the line below `[doctor] provider conn   :`.
- The local server may be down or running on a different port.
- Verify:
  ```bash
  curl -s http://127.0.0.1:11434/api/tags    # ollama
  curl -s http://127.0.0.1:8080/v1/models    # llama.cpp
  ```
- Update `base_url` in your config to match the actual server.

### `glm-5.3-flash:cloud` not found

- Cloud models in Ollama may not be available in your local environment.
- Run `ollama list` to see available model names, and start with `--model <existing>`.

## OpenCode Issues

### OpenCode Go: `HTTP 400` + `MissingSessionID`

```
FAIL: provider error (opencode): HTTP 400 Bad Request
    detail : {"type":"error","error":{"type":"MissingSessionID","message":
              "Error from provider (Console Go): Request is missing
               x-opencode-session and cannot be routed efficiently."}}
```

- The OpenCode Go endpoints require every request to carry a **stable
  `x-opencode-session`** header, so the gateway can route it and reuse its
  prompt cache. agent-cli builds that predate this requirement sent no such
  header, so *every* Go request failed — on both wire formats, for every model,
  with a perfectly good API key. **Upgrade agent-cli**; current builds generate
  one id per agent and send it automatically.
- Nothing about your key or subscription is wrong here. To confirm that, and to
  tell this apart from a key problem, send the same request twice:

  ```bash
  curl -s -o /dev/null -w '%{http_code}\n' https://opencode.ai/zen/go/v1/chat/completions \
    -H "Authorization: Bearer $OPENCODE_API_KEY" -H 'content-type: application/json' \
    -d '{"model":"minimax-m3.1-flash","messages":[{"role":"user","content":"hi"}],"max_tokens":8}'
  # 400 without, 200 with:
  #   -H 'x-opencode-session: ses_probe_0001'
  ```

- To pin one id instead of the generated one, set `[provider.opencode]
  session_id`. This is unrelated to `persistent_session` (a local-mode server
  session); local requests send no session header.

### Unexpectedly hitting the cloud (Zen) instead of the local server

- `opencode` mode is selected by **API-key presence**: if the env var named by
  `[provider.opencode] api_key_env` resolves to a value, cloud mode is used.
- For local mode, omit `api_key_env` (or unset the variable) and point
  `base_url` at your `opencode serve` (default `http://127.0.0.1:4096`).

### Connection refused / `provider conn : FAIL` (local opencode)

- `doctor` prints `FAIL: …` on the line below `[doctor] provider conn   :`.
- `opencode serve` is not running or is on a different port.
- Start it, then `curl -s http://127.0.0.1:4096/session` to confirm, and verify
  `base_url`.

### Local mode: the model can't call bash/fs tools

- Known v1 limitation: agent-cli tool specs are **not** forwarded to a local
  `opencode serve` (session-API tool schema unconfirmed). Use cloud mode if you
  need tool use. See [`doc/providers/opencode.md`](providers/opencode.md).

### Cloud: `ModelError` / 404 / wrong wire format

- `{"error":{"type":"ModelError","message":"Model X not supported"}}` means
  the `model` id is not served by that endpoint (auth was fine — the request
  reached the gateway). Pick a valid id from `{base_url}/models`. This arrives
  with HTTP 401, so older builds printed a misleading "API key invalid" hint —
  the `detail:` body is authoritative, and current builds hint at the catalogue
  instead.
- **The Go endpoint serves open-weight models only.** `claude-*` ids are served
  by `https://opencode.ai/zen/v1`, not `https://opencode.ai/zen/go/v1`; asking
  Go for one is the most common cause of this error.
- Choose the wire format with `[provider.opencode] api` and pair it with the
  matching `base_url`: `api = "openai"` → `{base_url}/chat/completions`;
  `api = "anthropic"` → `{base_url}/messages`. For the "go" endpoints use
  `base_url = "https://opencode.ai/zen/go/v1"`. A format/endpoint mismatch
  typically yields 404 or a parse error.

### `persistent_session` seems to forget context / starts a new session

- The session is intentionally recreated when conversation history is cleared
  (`/clear`) or the system prompt changes (e.g. `/reload-persona`), and once
  transparently on a stale-session server error. This is expected; prior
  context is rebuilt from agent-cli's replayed history.
- `persistent_session` is ignored in cloud mode (no local session concept).

## Claude Code Backend Issues

Applies to `kind = "claude-cli"`, which drives the local `claude` CLI as a
child process. Full reference: [`doc/providers/claude-cli.md`](providers/claude-cli.md).
Behaviour below was checked with Claude Code `2.1.358`. For `codex-cli` see
[`doc/providers/codex-cli.md`](providers/codex-cli.md#troubleshooting).

### `Claude Code executable not found` at startup, or `doctor` reports `bin ...: NOT found`

- `agent-cli providers` prints `bin <bin>: NOT found`; `doctor` prints
  `[doctor] claude binary   : <bin> ... NOT found`.
- `[provider.claude-cli] bin` (default `claude`) could not be resolved. A value
  containing a path separator is used as-is; anything else is looked up on
  `PATH` and must be executable.
- Install Claude Code, or set `bin` to an absolute path. `agent-cli doctor`
  prints the resolved path and the CLI's `--version` when it succeeds, and exits
  with a non-zero status when it does not.
- This backend has no `api_key_env`: authentication belongs to Claude Code
  itself, so a missing API key is never the cause here.
- The configuration that agent-cli generates selects this backend. To use another one,
  change `kind` with `agent-cli config edit`, or start with `--provider`, for example
  `agent-cli run --provider claude` for the Anthropic API.

### The turn ends with `claude-cli: turn timed out`

- The turn exceeded `[provider.claude-cli] turn_timeout_secs` (default `900`).
  The child process is killed and the session is dropped; the next turn starts a
  fresh child, so the REPL stays usable.
- Raise the limit for turns that legitimately run long (large refactors, test
  suites), or split the task.

### The model describes the tool it would use instead of using it

- `mode = "gateway"` and `tools = []` run Claude Code without tools: neither the
  built-in ones nor the MCP tools of your Claude account or settings are there,
  and the tools of agent-cli only if `agent_tools` names them.
- Switch to `mode = "delegation"` (the default) without an empty `tools` list to
  let Claude Code use its tools. To have the tools of agent-cli only, set
  `agent_tools = ["all"]`. To have the tools of one MCP server only, name it with
  `--mcp-config` in `extra_args`.

### Tools run without an approval prompt

- Expected for Claude Code's own tools: it executes them inside its own process
  and reports them afterwards, so `[runtime] auto_approve_tools`, `/auto`, and
  persona `allowed_tools` / `denied_tools` have nothing to gate.
- Restrict them with the backend's own keys: `permission_mode`, `tools`,
  `allowed_tools`, `disallowed_tools`.
- A tool of agent-cli that Claude Code calls (`agent_tools`) does ask, unless an
  allow rule matches, `/auto` is on, or the agent has no console (`serve`,
  `spawn`, `one-shot`). There only a `[permissions]` deny rule stops it.

### Claude Code or Codex does not use the tools of agent-cli

- Check `agent_tools`. Without the key only `send_to`, `list_agents` and
  `stop_agent` are offered, and only in the interactive start. With piped input,
  `one-shot`, `serve` and detached agents write the key to have any. Nor are there
  any by default with `mode = "gateway"`, `tools = []`, or the
  `"items"` and `"oneshot"` transports of `codex-cli`.
- `agent_tools` only narrows. `/tools` shows what there is to choose from:
  `[tools] enabled`, the persona and `[mcp]` decide that. A name in `agent_tools`
  that is no tool of the agent gives the warning `... is no tool of this agent and
  is not offered` at startup. What concerns the persona or a tool of an `[mcp]`
  server is known only with the first turn, and the interactive start does not
  show a warning that comes then.
- `list_agents` and `stop_agent` cover only agents that this agent created. To
  send a message to another one, say its name or id in the prompt; `/list` shows
  them.
- The sub-agents that Codex starts itself do not have these tools, and those of
  Claude Code may not have them. Ask for the call in the main conversation.
- `Claude Code is not connected to agent-cli's own server` means that Claude Code
  left the server out or could not connect to it. The turn goes on without the
  tools.

### `claude` does not start and the error mentions the MCP configuration

- On a machine where an administrator manages the MCP servers of Claude Code, it
  may refuse the server through which agent-cli offers its tools. The error then
  ends with a hint. Set `agent_tools = []` in `[provider.claude-cli]`.
- `--mcp-config names a server "agent-cli"` at startup: that name is reserved.
  Give your server in `extra_args` another name, or set `agent_tools = []`.

### The session stops early with a budget error

- `max_budget_usd` was reached (`error_max_budget_usd`, or the message Claude Code
  gives for it). Cost accumulates per
  Claude Code turn, and one user prompt can trigger several of them, so set the
  cap with headroom — a short session runs on the order of a few cents.

### Context appears to be lost between turns

- `session = "ephemeral"` re-sends the transcript every turn and adds
  `--no-session-persistence`; the default `"persistent"` reuses one Claude Code
  session and sends only new messages.
- A child killed **between** turns is absorbed silently — the next turn respawns
  it — while a child killed **mid-turn** surfaces an error and the turn ends.
  Either way the following turn runs on a fresh child, which gets the whole
  conversation so far, replies included. A cancelled turn has the same effect.
- `/clear` starts a new conversation in Claude Code, too. `/reload-persona` does
  so when it changes the system prompt. When the system prompt or the offered
  tools of agent-cli change, the new one gets the conversation so far.
- With `transport = "oneshot"`, `No conversation found` means that Claude Code no
  longer has the session. The next turn starts a new one with the whole
  conversation.

### Stray `claude` processes after exiting

- Children are spawned with `kill_on_drop`, so a normal exit — `/quit`,
  `Ctrl+D`, `Ctrl+C`, `SIGTERM`, `SIGHUP` — leaves none behind. A `claude` process that
  outlives the REPL was not started by `agent-cli`, unless `agent-cli` itself was
  killed (`kill -9`), which gives it no chance to end its child.

## Registry / IPC Issues

### Other processes don't appear in `/list`

- Most likely, the two processes have different `[runtime] registry_dir` settings.
- Check both with `agent-cli config show` and share the same `registry_dir`, then restart.

### Stale sockets / JSON files remaining

- Normally these are cleaned up automatically on process exit. Any of `/quit` / `/exit` / `Ctrl+D` / `Ctrl+C` (SIGINT) / `SIGTERM` / `SIGHUP` triggers `IpcServer` and `RegistryHandle` `Drop` implementations that delete the socket and meta JSON, so leftovers are rare. This also holds while MCP servers are still connecting, and for `one-shot`.
- Exception: `SIGKILL` (`kill -9`) or an OS force-kill during a panic may leave remnants.
- Running `agent-cli list` automatically cleans up stale entries (missing PID or missing socket).
- Manual cleanup:
  ```bash
  rm /tmp/agent-cli/*.sock /tmp/agent-cli/*.json
  ```

### `bind ... failed: Permission denied`

- Insufficient permissions on `registry_dir`. Create it with `mkdir -p` and verify `chmod 0700`.
- If a socket was created by root, ownership issues can occur. Clean up and recreate.

### A peer prompt was accepted but the peer never answers / never starts

A prompt that is socket-acked is queued, not started: each agent processes
exactly one multi-tool turn at a time and the prompt's turn begins only
after the one before it ends. The diagnostic ladder, read from the top:

- **Queued behind an in-flight turn** — the peer's conversation log still
  shows the previous turn (thinking/assistant/tool lines) and no new
  `peer_prompt` line yet. Nothing is lost: the prompt runs at the next
  turn boundary, where the peer also prints
  `[info] peer prompt received from <id>`. A long turn can hold the queue
  for its whole duration (each provider request is bounded by
  `request_timeout_secs`, default 900 s, per iteration, and tool calls
  have their own timeouts) — longer than the asker's 120 s reply window,
  so the asker may time out while the peer eventually processes the
  prompt. Two quick probes on the peer process: `pgrep -af` for a
  tool-child process, or `ss -tnp` for a held connection to the provider.
- **Parked on an unanswerable approval** — the interactive session was
  left mid-turn and the next tool call needs a y/N. The log ends with a
  `tool_call` that has no matching `tool_result`. Cancelling the turn
  (`Esc`, `Ctrl-C`, or `/cancel`) now denies the parked call and unwinds
  the turn, freeing the queue.
- **Shutting down** — once a shutdown begins, prompts are refused with
  `agent is stopping; message not accepted` instead of being acked into a dying queue.
- **Skipped by a stale cancellation** — the peer's log shows a
  `peer_prompt` record followed by
  `Error: prompt received while stopping; not processed` with no
  assistant record for that prompt, while the on-screen session printed
  `[info] prompt from <id> skipped: agent is stopping`. This was the old
  shape of a + `/cancel` cancellation: the per-turn cancel flag stayed
  raised after the turn unwound (or after `/cancel` with nothing running),
  and only a manually typed prompt cleared it. Since this fix the skip
  gate is the session's genuine stopping state, so a cancelled turn
  cannot strand the queue — if you still see skips, the session really is
  stopping (check the front-door `agent is stopping; message not
  accepted` answer).
- **Parked behind a full idle-notification channel** — the peer's log shows
  a `peer_prompt` record and nothing after it: no new turn, no skip, no
  error, and the sender saw the delivery succeed. The culprit was
  interactive only: every turn that ends while the user sits at an idle
  prompt (peer-driven turns) leaves an idle notification in an 8-slot
  channel; once eight sit there the display task parked on the ninth
  (an awaited send), stopped consuming agent events, and the agent parked
  mid-turn with the queue intact. Typing any prompt drains the stale
  notifications at submit and revives the queue — which is exactly why a
  manually typed prompt looked like the cure. Since this fix the
  notification is best-effort and can never park the display task; if you
  still see this shape, check for a binary older than this version.
- **Not actually a wedge** — a `[error]`/`[error] decoding` line and its
  `[error]` print means the turn ended; `WARN failed to send PromptReply`
  on the peer means the asker left before the reply arrived (a late
  reply, not a lost turn).

## REPL Issues

### A prompt reports `[answer]`, `[failed]` or `cancelled` instead of showing its text

On a terminal every prompt you enter runs in a **sub-agent**, a process of its own; the main process only assigns prompts (see [`doc/usage.md`](usage.md), "Main agent and sub-agents"). There is therefore no live text, no reasoning and no tool output while it works — the answer arrives only when complete:

- `[answer] <sub-agent> · <time> · <start of the prompt>` — the answer is below the head. An answer with no text shows `(no text)`.
- `[failed] <sub-agent> · <time> · …` — the turn failed; the reason is below the head. See "A prompt ends with `[failed]`" below.
- `[info] <sub-agent>: cancelled by user · …` — the prompt was cancelled (see "Cancelling while a sub-agent works" below).

What the model had written by then follows as `partial answer:`, unless the sub-agent was killed (the code keeps no text in that case). This replaces live text during a turn by design; `[ui] show_thinking` and `[ui] show_progress` have no effect in this start. The full reasoning, tool calls and results are in the sub-agent's conversation log (`[runtime] log_dir`).

### Nothing is pasted after selecting the log with the mouse

Start with `agent-cli doctor`: it prints the clipboard route in effect and,
for OSC 52, the prerequisites below.

- agent-cli copies by writing the **OSC 52** escape sequence to your terminal.
  Not every terminal accepts it, and several need it enabled first: xterm wants
  `allowWindowOps` (or `disallowedWindowOps` without `SetSelection`), and a few
  emulators have a "clipboard write" or "OSC 52" permission setting. The
  `[clip]` line saying `via osc52` means agent-cli *sent* it — the sequence is
  fire-and-forget, so a terminal that ignores it looks exactly like a success.
- **Inside tmux** both forms are written for one copy, because tmux delivers
  each under a different setting and their defaults differ:
  - the **bare** form is re-emitted by tmux to the outer terminal when
    `set -g set-clipboard on` — only `on` does this. The default is
    `external`, which reads pane clipboard attempts but never forwards one,
    so with the default the bare form goes nowhere;
  - the re-emission additionally needs tmux to see an `Ms` capability for the
    outer terminal — tmux's own terminfo table carries it for the common ones
    (`infocmp -x "$TERM" | grep Ms`; the `-x` matters, plain `infocmp` omits
    extended capabilities). `doctor` reports the route without trying to
    detect any of this from inside agent-cli, which no program can do
    reliably;
  - the **wrapped** passthrough form reaches the outer terminal when the pane
    option `allow-passthrough` is `on` — `set -g allow-passthrough on`. Its
    default has been **off** since tmux 3.3, which is why a stock tmux drops
    agent-cli's copy while the `[clip]` line reports success. Under the stock
    defaults tmux delivers **neither** form — no emission can change that,
    which is why both are sent (one `set -g` of either option puts a paste
    within reach).
- **The way round it** is to pipe the text to a clipboard command instead:

  ```toml
  [ui]
  copy_command = "wl-copy"                      # Wayland
  # copy_command = "xclip -selection clipboard" # X11
  ```

  Note that a command copies into the clipboard of the machine agent-cli runs
  on, which over SSH is not the machine you are looking at — that is exactly
  the case OSC 52 exists for.
- `[clip] copy failed via <command>` means the command itself failed; the exit
  status and its first line of stderr are in the message. agent-cli does not
  fall back to OSC 52 there, so a broken setting cannot look like a success.

### A selection copied nothing, or less than expected

- A click (or a drag over no characters) **prints nothing** since v0.26.0: the
  empty case is silent. A click was probably meant as a drag — press, move,
  then release.
- Only what the transcript still holds can be selected — `[ui] scrollback_lines`
  (2000 by default) — and the prompt line and the running turn's spinner are not
  part of the log.
- A selection larger than ~74 KB is **refused**, not truncated: the escape
  sequence has a size ceiling and a half-copy would be indistinguishable from a
  whole one. Select less, or set `copy_command`, which has no such limit.
- Dragging does nothing at all with `[ui] mouse_select = false` or
  `[ui] mouse_scroll = false`, and when stdin or stderr is not a terminal.

### `/quit` or `/exit` doesn't terminate

- This was a bug in older versions. The current version (fixed in T-504) reliably exits within 1 second via either `/quit` or `/exit`.
- If you're running an older binary that won't exit, use `Ctrl+C` (SIGINT) or `Ctrl+\` (SIGQUIT) to force-quit, then update to the latest version.

### `Ctrl+D` doesn't exit

- Same issue as above (T-504). In the current version, EOF detection triggers the shutdown channel, which aborts all tasks, deletes files, and calls `std::process::exit(0)`.

### Next prompt doesn't appear after a response / response mixes with previous prompt

- T-505 implemented prompt synchronization (`PromptState::Pending → Ready`), which ensures the next prompt is not drawn until the response completes (`AgentEvent::Done`).
- If symptoms persist, verify that the mechanism that always emits `Done` even on `provider.complete_stream` failure (in `agent/turn.rs`) is working. On errors, the sequence is: error message → `Done` → new prompt.

### Approval `y` being consumed as the next user input (old bug)

- T-506 replaced direct `std::io::stdin` reads with the approval channel (`mpsc::Sender<ApprovalRequest>` + `oneshot::Sender<Verdict>`). This bug no longer occurs in the current version.
- The approval screen shows `[tool approval] <tool> <args>` and `approve? [y/N]:`. Only `y` / `yes` is accepted as approval; any other word counts as denial. A blank line is a denial with piped input; in the interactive start it does nothing, and the question stays.

### Tired of approving every time

- During a session, switch to skip mode with `/auto on` (`/auto off` to return, `/auto status` to check).
- To persist, add `[runtime] auto_approve_tools = true` to the config file, or use `--auto-approve-tools` at startup.

### Screen filled with `[thinking]` output (especially with `glm-5.3-flash:cloud`)

Long-reasoning models like `glm-5.3-flash:cloud` emit large amounts of thinking tokens before the response body. With piped input agent-cli renders these as `[thinking] <text>` lines (the interactive start shows none), which can fill the output and make the actual response hard to see.

Workaround: change `[ui] show_thinking` in `~/.config/agent-cli/config.toml` and restart `agent-cli`.

| Value | Behavior | Recommended when |
|-------|----------|------------------|
| `"hidden"` | Never print `[thinking]` lines | You don't need thinking, just the response |
| `"collapsed"` (default) | Truncate each delta to "first 80 chars + `...`" on one line | You want to see that thinking happened but don't need details |
| `"expanded"` | Full text (previous behavior) | Debugging or you want the full reasoning trace |

Changes require `agent-cli` restart (runtime toggling is not supported). See [`doc/config.md` §8](config.md#8-ui-display-mode) for implementation details, and `src/app/indicator.rs::display_event` / `src/config/sections.rs::ShowThinkingMode` for the code.

### When `[info] max tool-use iterations reached` appears

| Item | Description |
|------|-------------|
| Type | `AgentEvent::Info`; in the interactive start the prompt counts as failed |
| Trigger | The AI cycles through `tool_use → tool result → tool_use → ...` for a single user input and reaches the `[runtime] max_tool_iterations` cap (default 24) |
| What happens next | With piped input the turn ends with `Done` and the next line is read. In the interactive start the prompt ends as `[failed]` with `max tool-use iterations reached`, and what the model had written follows. `one-shot` prints it as an error on stderr and exits 1 |
| Impact | With piped input it is an `[info]` line, not an `[error]`. In the interactive start it is reported as `[failed]` and written to the conversation log as an error. The conversation is preserved |

Meaning: The AI kept calling tools iteratively without reaching a conclusion. This is a guard mechanism (`agent/turn.rs::process_turn` applies `self.config.runtime.max_tool_iterations.max(1)`) to prevent infinite loops.

User-side workarounds (in recommended order):

1. **Split the prompt**: Narrow the goal per request and give instructions step by step.
2. **Be more specific**: State the desired result (file, command, output example) explicitly. This reduces the AI's tendency to keep "exploring" with tools.
3. **Exclude unnecessary tools with `denied_tools`**: Add `denied_tools: [read, write]` in the persona file to prevent the AI from calling irrelevant tools.
4. **Reset the conversation**: Run `/clear` to wipe history and retry with a fresh instruction.
5. **Raise `[runtime] max_tool_iterations`**: Edit the config file to increase the cap (default 24, min 1, max `u32::MAX = 4,294,967,295`). For multi-step orchestrators, try 32/48; for long autonomous runs, 64-256. Changes take effect on `agent-cli` restart. See [`doc/config.md`](config.md) section `[runtime]` for details.

### When an answer is cut off or refused

- **`the answer was cut off …`** — the answer reached the output limit or filled the context window. Raise `max_tokens`, use `/clear`, or ask for less at once. The prompt counts as failed, and what the model had written is shown. If the answer has complete tool calls, they run and the prompt goes on; a call cut in half does not run.
- **`refusal: …`** / **`content_filter: …`** — the service declined the request, and no tool call of the answer runs. Use `/clear`, then put it differently; the service may go on refusing while the prompt is in the conversation.
- **`the stream ended before the answer was complete; not run: …`** — the connection or the service ended the answer before its tool calls were known to be complete, and none of them ran. Send the prompt again.

### Cancelling a running turn

Press `Esc` (or `Ctrl+C`), or enter `/cancel`, while a sub-agent works on your prompt. The order in which prompts are cancelled and the messages are in "Cancelling while a sub-agent works" below. At the **tool-approval prompt** `Esc` or `Ctrl+C` denies the tool and cancels the prompt of the sub-agent that asked. If a `!` command is running, the first `Esc` stops that command and the next one cancels a prompt. With piped input there are no keys; there `/cancel` stops a turn that a peer prompt started.

What cancelling does — and does not — do:

| Item | Behaviour |
|------|-----------|
| The prompt | Stays free; it never waits for the model or the tool. The next prompt is accepted straight away |
| Remaining output | The cancelled turn's remaining output is discarded, so it cannot print over the new prompt |
| Queued lines | Dropped, with a notice giving the count (`[info] 2 queued lines dropped (still in the input history)`). `↑` brings each back |
| Conversation history | Preserved. The partial answer stays, and any tool call left without a result is recorded as `cancelled by user`, so the next prompt is a valid request (no provider `HTTP 400`) |
| A process the tool already spawned | Ended: a running `bash` or `monitor` command gets `SIGTERM` with everything it started, and `SIGKILL` 0.3 s later. What it has changed stays; its output is discarded. For what is not found see [`bash`](tools.md#bash) |
| Approval prompt | `Esc` or `Ctrl+C` there denies the tool and cancels the prompt of the sub-agent that asked |
| An idle prompt | Unchanged: `Esc` leaves history browsing or clears the line, and `Ctrl+C` on an empty line exits |

### How do I see what a sub-agent is doing / its status row is missing

While sub-agents work, each one with a prompt shows a row above the prompt line: its name, the time since it got the prompt, and its activity — `starting`, `working`, `tool <name>`, `waiting for approval` or `cancelling`. Waiting prompts count at the end of the last row as `[n waiting]`.

| Symptom | Cause / remedy |
|------|------|
| No row for a sub-agent | Idle sub-agents (they have no prompt) have no row; `/list` shows them. A sub-agent that is only starting appears as `starting` |
| The rows are replaced by `… +N more` | The rows take at most a third of the screen height; the first rows are replaced when space runs out |
| The activity does not advance | It comes from the registry and is refreshed periodically; a sub-agent stuck for a long time has likely lost its provider connection — cancel it with `Esc` |
| The row says `waiting for approval` but nothing is asked | The approval can be on screen above — see "A tool call needs approval, but a sub-agent asked for it" below |
| `/background` (or `/bg`) does nothing | Working as intended: on a terminal every prompt already runs in a sub-agent, so there is nothing to move |

### A tool call needs approval, but a sub-agent asked for it

A sub-agent never approves its own tool call. Every call that no `[permissions]` deny rule refuses is asked at the main prompt, as `[tool approval] <sub-agent> <tool> <arguments>` with the sub-agent named first, and the ordinary rules decide — deny and allow lists, `/auto on`, and the `y` / `N` answer (default denial).

| Symptom | Cause / remedy |
|------|------|
| `[info] approval request withdrawn` appears, and the question is gone | The prompt the call belonged to ended meanwhile: the sub-agent was cancelled or stopped, or its turn ended first. Nothing was run, and nothing is waited for any more |
| Every call is asked although `/auto on` is set | `/auto` is followed live, so a persistent ask points at the rules: a `[permissions]` deny rule refuses regardless — it also prints `[info] <sub-agent>: <tool> denied by permission rule: <rule>` |
| A denial is final for the session | No. It answers one question; the same call comes back as a fresh question. Lasting prevention is a deny rule |
| The request is taller than the screen | It is followed by a line that says so; control and invisible characters are shown as `\u{…}` so the call cannot be mistaken for something else |

### A prompt ends with `[failed]`

In the interactive start the process that answers your prompt is a sub-agent of its own. If it dies, is stopped (`/stop <peer>`, `agent-cli stop`), or the connection is lost while it still has your prompt, the prompt is not sent to another agent and is **not retried**: its tools may have taken effect already. It is reported instead:

- `[failed] <sub-agent> · <time> · <start of the prompt>`, followed by the reason:
  `the sub-agent ended without an answer; tools it ran may have taken effect`
- What the model had written by then follows as `partial answer:`, unless the sub-agent was killed (then the screen shows only the `[failed]` line).
- The next prompt works as usual, in a fresh sub-agent if need be.

### A prompt ends with `[failed]`: the sub-agent did not start

Every prompt runs in a sub-agent process, so its start can fail before any model call. The prompt is reported `[failed]` with `the sub-agent did not start:` and the reason:

- **A broken configuration or persona file** — the sub-agent reads the config and persona files itself at its start; an error there fails just this prompt.
- **A replaced binary** — the running image is refused when a sub-agent gets a protocol it does not know: `agent-cli was replaced; restart it`. The start falls back to re-exec'ing the running image, so a sub-agent usually still starts right after `agent-cli update`; a restart of agent-cli clears the mismatch for good (see `install.sh` notes about building and replacing `~/.local/bin/agent-cli`).
- **A busy or unusable socket, no provider key**, or anything else the start checks before serving.
- **No answer within 10 s** — `the sub-agent was not ready within 10 s`.

The failed prompt is not retried; the next prompt works as usual.

### Cancelling while a sub-agent works

In the two-level start `Esc` (as well as `Ctrl+C` and `/cancel`) first drops your waiting prompts, then cancels your latest running one; each further press cancels the next. At the approval prompt `Esc` or `Ctrl+C` denies the tool and cancels the prompt of the sub-agent that asked. `[info] cancelling <sub-agent>` is printed at once; the prompt is reported `[info] <sub-agent>: cancelled by user · …` when it has stopped. A sub-agent that does not stop within 10 s is reported cancelled anyway and its process is ended (`[info] <sub-agent> did not stop within 10 s; ending its process. What it was doing may have taken effect`); it then has 2 s to end before it is killed. Cancelling does not retry the prompt. See [Cancelling](usage.md#cancelling) in [`doc/usage.md`](usage.md).

Details:

- A waiting `/clear` or `/reload-persona` is dropped with the prompts; the lines stay in the input history. `↑` brings each back.
- `/cancel` with nothing running or waiting says `[info] nothing to cancel`.
- A command `bash` or `monitor` runs is ended, but what it did until then stays; see "Cancelling a running turn" above.

### `/background` does not move the turn

In the interactive start there is nothing to move. The only answer is `[background] prompts already run in sub-agents; the prompt is free`. Enter the next prompt; it runs beside the others. With piped input, or on a terminal without raw mode, a line is read only when no turn runs; the answer there is `[background] nothing to hand over: no turn is running`.

### The spinner / elapsed time is missing, or looks wrong

The interactive start draws no spinner; it shows a row for each working sub-agent (see "How do I see what a sub-agent is doing / its status row is missing" above). The spinner appears only on a terminal that cannot be switched to raw mode. While a turn runs there, the REPL shows the line being executed and, beneath it, a spinner with the elapsed time, ending as `✔ <elapsed>` (`✗ <elapsed>` after an error).

| Symptom | Cause / remedy |
|------|------|
| Nothing is drawn | It requires **both** stdin and stderr to be terminals. Piped or redirected output, `agent-cli serve`, and `[ui] show_progress = false` all disable it — by design, so redirected output stays free of escape sequences |
| The spinner stops while an answer streams | Expected: the row is not redrawn while the cursor sits in the middle of a streamed line. The flowing text is the sign of activity; the spinner returns at the next complete line |
| `[tool-call]` lines look truncated | Also expected while the indicator is on: the call is cut to one terminal row with `…` so the spinner stays directly beneath it. Set `[ui] show_progress = false` to get the full arguments back |
| The spinner or `✔` shows as `?` / boxes | The terminal font has no braille or check-mark glyphs. The layout is unaffected; set `[ui] show_progress = false` if the substitutes are distracting |
| A stray row is left behind after resizing | Resizing mid-turn can leave one row of a previously drawn indicator on screen. It is cosmetic and disappears with the next full turn |
| Dragging to select text does nothing | Mouse reporting is on so the wheel scrollback works. Hold **Shift** while dragging (the usual terminal override), or set `[ui] mouse_scroll = false` — see "The mouse wheel does not scroll, or the mouse behaves oddly" below |
| A tool result ends in `… +N more lines` | Expected while the indicator is on: the on-screen copy is cut to five rows so it cannot push the spinner off the screen. The model still receives the whole result, and the full text is in the conversation log (`[runtime] log_dir`). `[ui] show_progress = false` prints it in full |
| Reasoning disappears when the turn ends | Expected: the block belongs to the running turn. The full reasoning is written to the conversation log; set `[ui] show_progress = false` to get the old inline `[thinking]` output in the scrollback instead |

### A child's report did not arrive, or arrived as an answer

A child hands a result back with `send_to` and `delivery="report"` (see [`doc/tools.md`](tools.md)).

| Symptom | Cause / remedy |
|------|------|
| The parent shows `[info] peer report from … : N characters` and nothing else | Working as intended: a report is added to the conversation and costs no turn. Ask the parent about it and the answer uses it |
| The report arrived while the parent was running another turn | Nothing is lost: the report is added to the conversation before the turn's next request to the model, or after the turn; with `claude-cli` and `codex-cli` always after it, and in an interactive start it reaches the model with the next prompt. A prompt opens the next turn. Cancelling the turn does not discard what is queued behind it |
| The parent answered the report instead of only recording it | It was sent as a prompt. Either `delivery` was omitted (the default is `"prompt"`), or the peer is an older agent-cli — in that case the tool result says `does not support report delivery`, and the text was delivered as a prompt so that it still arrived |
| `unknown delivery "…"` | Use `"prompt"`, `"report"` or `"ask"`. The difference is whether the peer spends a turn, so an unrecognised value is refused rather than guessed |
| A child never reported | Nothing makes a child report automatically — the parent's prompt has to ask for it. Check with `agent-cli list` that the child is still running, and remember it processes one message at a time, so it will not report until its current task ends |
| `timed out waiting for reply after 120s` | That is `delivery="ask"`, which waits for an answer. A child busy with a long first task cannot answer in time; hand out work fire-and-forget and have it report back instead. If the peer was stopped in the meantime it says so: `peer <peer> stopped before replying (…)` — the registry is consulted at the timeout before the plain text is returned |
| `[error] provider stream ended mid-body (provider <p>, model <m>): error decoding response body` | The model's streaming response was cut before it finished (relay reset, connection dropped mid-body) in this session's own turn — not a `send_to` fault. Retry the turn; recurring on one relay/model points at that endpoint, and the conversation log now records these as `"kind":"error"` events |
| The parent's conversation grew and it is not obvious why | Every report is one `[info]` line on screen and a `peer_context` entry in the conversation log (`[runtime] log_dir`), which keeps the full text |

### An agent cannot create, see or stop another agent

An agent manages its own peers with the `spawn`, `list_agents` and `stop_agent` tools (see [`doc/tools.md`](tools.md)).

| Symptom | Cause / remedy |
|------|------|
| `child limit reached: N live child agent(s) …` | Working as intended: `[spawn] max_children` (default 4) bounds how many live children one agent may have. Stop one with `stop_agent` to free a slot, reuse an existing child with `send_to`, or raise the limit |
| `spawn depth limit reached: this agent is at depth D …` | `[spawn] max_depth` (default 2) bounds how deep a chain of tool-spawned agents may go. Agents that deep must do the work themselves. Note that an agent started with `agent-cli spawn` is a root at depth 0, so each tree is bounded separately |
| `spawning is disabled: [spawn] max_children is 0` | Autonomous creation is switched off by configuration. `agent-cli spawn` and `/spawn` still work — the limits bind the tool only |
| The model says it has no way to create an agent | `spawn` is **not** in the default `[tools] enabled`; add it. `list_agents` and `stop_agent` are enabled by default |
| `"<name>" is not in your tree: you did not create it` | An agent may only stop agents it spawned (and their descendants). Use `agent-cli stop <peer>` or `/stop <peer>` to stop anything else |
| `list_agents` says `no agents below this one` but `agent-cli list` shows peers | Those peers belong to another agent — usually a previous session, since each REPL run is a new agent id. They are still visible and stoppable from the command line |
| A peer keeps running after the agent that created it exited | Expected: peers are detached by design. They remain in the tree by id, and `list_agents` marks a descendant whose intermediate agent is gone as `no longer running`; stop them with `stop_agent`, `agent-cli stop`, or `agent-cli groups` + `stop` for a whole cohort |
| A registry entry written by an older version | Loads unchanged and counts as a root (no ancestors, depth 0), so it is listed and stopped from the command line as before; it is nobody's child, so no agent's tools will touch it |

### `!` does not run my command, or the command misbehaves

`!<command>` runs a command typed at the prompt (see [`doc/usage.md`](usage.md), "Running Shell Commands (`!`)").

| Symptom | Cause / remedy |
|------|------|
| The line was sent to the model instead of being run | The `!` has to be the **first** character of the line, and `[shell] enabled` must be true. With it false, a `!` line is an ordinary prompt by design |
| `!vim`, `!less`, `!top` or `!ssh` hangs or shows nothing | Expected: the command has pipes, not a terminal, so full-screen and interactive programs cannot work. Press `Esc` and run those in a separate terminal |
| A command that waits for input never finishes | Its stdin is closed (the terminal belongs to the REPL), so it gets EOF, not your keystrokes. Pass the input on the command line, or from a file |
| `!cd somewhere` has no effect on the next command | Each `!` is its own `bash -lc`, so directory changes and exported variables do not persist. Use `!cd somewhere && make` |
| `[shell] timed out after 120000 ms` | The command outran `[shell] timeout_ms` and the whole job was killed. Raise the setting, or run long jobs in another terminal |
| The model does not seem to know the output | `[shell] context = false` keeps commands to yourself. With it on, the output is added to the conversation and is used from the **next** question onwards; `/clear` discards it like any other message |
| The model got only part of a long output | `[shell] max_output_kb` bounds the copy the model receives, keeping the end of the output. The screen still showed everything, and the full text is in the conversation log |
| A command survived after agent-cli was killed | `Esc`, the timeout, `/quit`, `Ctrl+D`, `SIGTERM` and closing the terminal (`SIGHUP`) all stop the job. A `SIGKILL` leaves no chance to clean up |

### The mouse wheel does not scroll, or the mouse behaves oddly

The wheel scrolls the session log while the prompt stays pinned (see [`doc/usage.md`](usage.md), "Scrolling Back Through the Session").

| Symptom | Cause / remedy |
|------|------|
| The wheel does nothing | There may be nothing to scroll yet: the log has to be longer than the screen. Otherwise the feature is off — `[ui] mouse_scroll = false` or `[ui] scrollback_lines = 0` — or the display is not an interactive terminal (piped or redirected output, `agent-cli serve`), where no transcript is kept |
| Selecting text with the mouse stopped working | Expected while the scrollback is on: the terminal reports mouse events to agent-cli instead. Use your terminal's override (usually holding `Shift`) to select, or set `[ui] mouse_scroll = false` to give the mouse back to the terminal |
| The terminal's own scrollbar / wheel no longer reaches older output | Same cause. agent-cli's own scrollback replaces it while the REPL is in the foreground; `Shift`+wheel usually still reaches the terminal's |
| Scrolling stops before the start of the session | `[ui] scrollback_lines` (2000 by default) bounds what is kept; older lines are dropped. The full conversation is still in the log (`[runtime] log_dir`) |
| Output from a running turn does not appear while scrolled | Intended: the view stays where you put it. It is all there when you scroll back to the bottom or press `Esc` |
| `Esc` did not cancel the turn | The first `Esc` returns from the scrolled view to the live one and is consumed there; press it again to cancel |
| The screen looks stuck in a scrolled view | Press `Esc`, or scroll back to the bottom. Exiting the REPL always returns to the normal screen, including after `Ctrl+C` / `Ctrl+D` |

### Mouse input arrives as escape-sequence-like text, or typing turns heavy and stops registering (old bug, v0.24.x)

The interactive input path used to read the terminal through overlapping
workers: a fresh polling worker every cycle, the event drain on the loop
thread, and a synchronous cursor query during a turn — several readers
against the one terminal reader the platform provides. Under heavy output
the readers starved each other, and a desynchronized byte stream could put
the leftover mouse-report bits (`0;10;5` shapes) on the prompt line as if
typed.

- Fixed in **v0.25.0**: a single thread (`input-pump`) now owns every
  terminal read of the session, and the cursor query is routed to that
  thread, so the readers can no longer race.
- If you still see garbled input on a newer version, check what is left
  behind your terminal: an emulator with unusual byte-splitting behaviour,
  a cable/pty wrapper that mangles reports, or another process left mouse
  reporting enabled before agent-cli started (`printf '\033[<u'` style
  state survives across processes on some emulators). Sending a fresh
  reset and restarting the session is the recovery of record.

### The colours are missing, wrong, or end up in a file

The REPL colour-codes its output (see [`doc/usage.md`](usage.md), "Colours on Screen"). Colour is resolved once at startup, separately for stdout and stderr.

| Symptom | Cause / remedy |
|------|------|
| No colour at all | `"auto"` (the default) colours a stream only when it *is* a terminal. Piped or redirected output, `agent-cli serve`, `NO_COLOR` set to a non-empty value, and `TERM` unset or `dumb` all leave it plain. Set `[ui] color = "always"` to force it |
| The answer is plain but the tool lines are coloured | Working as intended: `agent-cli run > answer.txt` from a terminal leaves stdout plain and keeps stderr coloured, so the captured answer is clean |
| Escape sequences (`ESC[1;36m`) show up in a file or a pipe | Something forced colour on: `[ui] color = "always"`. Use `"auto"` (or `"never"`) for redirected output |
| The colours are unreadable, or `dim` text is invisible | Only the ANSI 16 foreground colours are used, so the shades come from your terminal's own palette — adjust it, or set `[ui] color = "never"` |
| Colour appears in the log file or in `agent-cli` subcommand output | The conversation log and the non-REPL subcommands are never coloured by this setting. Escape sequences there come from the tracing logger, which follows `NO_COLOR` and `RUST_LOG` instead |
| The prompt or the spinner is drawn in the wrong place | Colour adds no printable columns and every line is measured before it is styled, so this is not a colour problem — see "The spinner / elapsed time is missing, or looks wrong" above |

## Shell Tool Issues

### `timed out after <N> ms: ...`

- The command exceeded its timeout. The value is `[tools.bash] timeout_ms`
  (default `120000`, i.e. 120 seconds) unless the call itself passed a
  `timeout_ms` argument, and `<N>` in the message is the value that applied.
- Raise `[tools.bash] timeout_ms`, or instruct the AI to use shorter commands.
- For a command that is meant to run long, the `monitor` tool is the better fit:
  it collects output while the command runs. See [`doc/tools.md`](tools.md).

### Output ending with `...[truncated]`

- Output exceeded `max_output_kb` (default 256 KB) and was truncated. Increase the threshold.

### `tool_result ERR: spawn error: ...`

- The line reads `[tool-result <mark>] bash: spawn error: ...`.
- `bash` was not found or is not executable. `agent-cli doctor` also detects this in its bash check.
- This application only supports Linux.

## Persona Issues

For detailed troubleshooting, see [`doc/personas.md`](personas.md) section 11 "Troubleshooting".

### `persona file not found: ...` at startup

- The path specified via `--persona` or `[runtime] persona_file` does not exist.
- The default path (`<agents_dir>/<name>.md`) silently falls back to the project-local `.agent-cli/persona.md` and then to the built-in default if the file is missing.

### `role` is required error

- The YAML frontmatter at the top of the persona file has an empty `role`: ``persona error: `role` is required in persona frontmatter``. If the key is missing, the message is ``persona error: invalid YAML frontmatter: missing field `role` ``.
- See the example in `example/agents/coder.md`.

### `/reload-persona` doesn't seem to take effect

- Did you edit the persona file? Check the path with `/persona`'s `source` line.
- The system prompt changes in the next response after reload.
- In the interactive start the sub-agents end and new ones take over the whole file, `allowed_tools` / `denied_tools` / `model` / `temperature` included. With piped input only the system prompt is updated; the rest requires a restart.

## Config File Issues

### `error: config file not found: ...`

- Every explicit path specified via `--config` or `AGENT_CLI_CONFIG` must exist; it will not be auto-generated.
- A project-local `./.agent-cli/config.toml` is used only when it already exists; it is never auto-generated (its absence falls through to the default path).
- The default path (`~/.config/agent-cli/config.toml`) is auto-generated on first run, unless a project-local file exists. `agent-cli setup` creates it whenever nothing is there yet.

### ``missing field `provider` ``

- No configuration file in use has a `[provider]` section. Often the current directory has a `.agent-cli/config.toml`, for example from aiprj, and your own `~/.config/agent-cli/config.toml` does not exist: a project-local file keeps it from being generated.
- Run `agent-cli setup`, which creates it, and set your provider there. If the file exists, `setup` leaves it alone: add the section yourself.

### `... is a link to ..., which cannot be read` (`agent-cli setup`)

- `~/.config/agent-cli/config.toml` is a link that leads nowhere. Create the file it leads to, or remove the link and run `agent-cli setup` again.

### `provider error (claude): [provider.claude] missing`

- The config file may be missing or have a broken `[provider.claude]` section.
- Check the TOML structure with `agent-cli config show`.

### `config error: [provider.<name>] missing key "model"` (also `base_url`, `api`)

A `[provider.<name>]` section of your own — one that carries the key `api` —
lacks a key it needs. There are no built-in defaults for such a section:
`model`, `base_url` and `api` must all be written out.

- Add the key the message names: in `[provider.acme]`, `model = "some-model"`, `base_url = "https://…"` and `api = "openai"`.
- For `missing key "api_key_env"`: the section speaks the `"anthropic"` wire, which always sends a key. Write `api_key_env = "ACME_API_KEY"`. No key of another variable is used in its place, so that a key is never sent to an address the section names without the section asking for it.
- If the section was never meant to be a provider, leave the key `api` out of it: a section without `api` is kept and has no effect, as every unknown section was before. See [`doc/config.md`](config.md#a-provider-of-your-own-configured-providers).

### `config error: [provider.<name>] api "<word>" is not "openai" or "anthropic"`

The key `api` names the wire, and only two words are spoken: `"openai"` (Chat
Completions, `Authorization: Bearer <key>`) and `"anthropic"` (Messages,
`x-api-key`).

- Write `api = "openai"` or `api = "anthropic"` in the named section.
- Or leave `api` out — the section then stays an ordinary kept-and-ignored one.

### `provider error (<name>): … env var <VARIABLE> not set` with a `[provider.<name>]` section

On the `"anthropic"` wire the key is required: either the section names no
`api_key_env` at all, or the variable it names is unset or blank.

- Set `api_key_env = "<VARIABLE>"` in the section and put the key into that variable (`export <VARIABLE>=…`). A blank value counts as not set.
- If the service needs no key, set `api = "openai"` instead: on that wire a section without `api_key_env` sends no key header at all.

## Build / Install Issues

### `cargo install` fails with `--locked`

- This occurs when `Cargo.lock` is not in the repository. `install.sh` automatically retries without `--locked`, so this is usually not a problem.
- To install manually:
  ```bash
  cargo install --path . --root "$HOME/.local"
  ```

### `install.sh` says `cargo is required but not found.`

- The Rust toolchain is not installed.
  ```bash
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  source "$HOME/.cargo/env"
  ```

## Update Issues (`agent-cli update`)

### `cargo not found on PATH`

- `agent-cli update` upgrades by a **source build**, so it needs the Rust toolchain (`cargo`), like the installer. Install it as above, then re-run `agent-cli update`.

### `no published releases or vX.Y.Z tags`

- Only `agent-cli update --check` needs a published release: it compares the running version against the latest one. The update itself builds from `main` by default and does not need any release to exist.

### It rebuilds even though nothing seems to have changed

- Expected. Without `--ref` the target is the `main` **branch**, which carries no version to compare against, so there is no "already up to date" shortcut — the build always runs. Use `agent-cli update --check` to ask whether a newer release exists, or `--ref <tag>` to pin a release.

### Update check fails offline / rate-limited

- `--check` calls the GitHub API. With no network (or after hitting the unauthenticated rate limit) it errors without changing anything. Retry later. A plain `agent-cli update` still works: the lookup only fills in the `(latest: …)` banner there, and prints `(latest: unknown)` when it fails.

### `refusing to update without a TTY`

- When stdin is not a terminal (pipes, CI), the confirmation prompt cannot be answered. Pass `--yes` to proceed non-interactively, or `--check` to only report availability.

### Updating from a build tree

- The install prefix is derived from the running binary's path (`<prefix>/bin/agent-cli`). If you run `agent-cli` from `target/debug`, the resolved prefix shown in the confirmation may be unexpected — abort and run the installed binary, or pass an explicit prefix by reinstalling with `cargo install --root <prefix>`.

## aiprj Setup Issues (`agent-cli --setup-aiprj`)

### `refusing to set up aiprj without a TTY`

- `.agent-cli/config.toml` or `.claude/settings.json` exists in the directory and would be replaced, and without a terminal nobody can be asked. Nothing was changed. Run the command on a terminal, or move the named files away first.

### `cannot download the aiprj installer from ...`

- The end of the message gives the reason. With `404 Not Found`, `AIPRJ_BRANCH` names a branch that aiprj does not have; unset it to use `main`. Otherwise check the network; `https_proxy` is honoured. Nothing was changed.

### `the aiprj installer failed (exit status: ...)`

- The installer prints its own reason above this line, for example `curl not found` or a failed download. It needs `curl` and `tar`. Some files may have been copied already; run the command again when the cause is gone.

### ``missing field `provider` `` after the setup

- The installed `.agent-cli/config.toml` has no `[provider]`; it is meant to lie over your own `~/.config/agent-cli/config.toml`. Create that one with `agent-cli setup` and set your provider there.

### Tools run without a question in that directory

- The installed `.agent-cli/config.toml` sets `auto_approve_tools = true`. Set it to `false` there, and take `"spawn"` out of `[tools] enabled` if agents are not to create agents. Removing aiprj with its installer leaves this file in place.

## MCP Issues

`agent-cli mcp list` and `agent-cli doctor` show each configured server's status;
start there. MCP is a **client** feature: agent-cli connects to servers declared
in `[[mcp.servers]]` over **stdio** or **HTTP**. See [`doc/config.md`](config.md) `[mcp]`.

### An MCP server is skipped at startup / shows ERROR

- A server that fails to launch, handshake, or list within `init_timeout_ms` is
  logged (`mcp server '<name>' skipped: …`) and skipped — the rest of agent-cli
  runs normally. Run `agent-cli mcp list` to see the exact error per server.

### `failed to launch '<command>'`

- The `command` is not on `PATH` (or the absolute path is wrong). Verify it runs
  standalone first (e.g. `npx -y @modelcontextprotocol/server-filesystem …`).
  Set `env` / `cwd` in the server entry if the server needs them.

### `handshake timed out`

- The server did not complete `initialize` + `tools/list` in time. Raise
  `[mcp] init_timeout_ms`, or check the server's own logs — a server that prints
  non-JSON banners to **stdout** breaks the JSON-RPC stream (agent-cli expects
  newline-delimited JSON-RPC on stdout; diagnostics belong on stderr).

### A server tool does not appear to the model

- Tools register as `mcp__<server>__<tool>`. Confirm the name with
  `agent-cli mcp list`. If a persona sets `allowed_tools`, the MCP name must be
  in it; if it sets `denied_tools`, make sure the MCP name is not excluded. A
  server with `enabled = false` is not connected.

### HTTP server: connection refused / TLS / timeout

- For `transport = "http"`, verify the `url` is reachable (`curl -i <url>`) and
  the TLS certificate is valid. An unreachable endpoint is reported by
  `agent-cli mcp list` and skipped; raise `[mcp] init_timeout_ms` for a slow
  server.

### HTTP server: `401` / `403`

- The endpoint needs auth. Set `api_key_env` (its value is sent as
  `Authorization: Bearer <value>`) and/or static `headers` in the server entry.
  `agent-cli mcp list` shows `api_key_env '<VAR>' is not set` when the variable
  is missing.

### HTTP server: `transport=http requires a url`

- An `http` server has no `url`. Add `url = "https://…/mcp"`.

### Only stdio and HTTP (Streamable) servers work

- The supported transports are **stdio** and **Streamable HTTP**; the legacy
  two-endpoint HTTP+SSE transport, OAuth, and MCP resources/prompts are not
  connected this release.

## Context-efficiency Features (opt-in)

These are all default-OFF; see [`doc/config.md`](config.md) §11.

### `[info] history compacted: ...` appears mid-conversation

- Not an error. With `[history] enabled = true`, when the estimated context
  exceeds `max_context_tokens` the oldest turns are summarized, or
  dropped if there is no summary or it does not fit. The system/persona prefix and the most recent `keep_recent_turns`
  are always kept; earlier summaries are folded again or dropped like any old
  turn. Raise `max_context_tokens` / `keep_recent_turns`, or set
  `enabled = false`, to change this.

### Older details seem lost after a long session

- Expected when `[history] enabled = true`: old turns are condensed into a
  summary. Increase `keep_recent_turns` or `max_context_tokens` to retain more
  verbatim, or disable history management.

### Claude `prompt_cache = true` but no apparent speed-up

- The cache has a ≈5-minute TTL and only helps on a stable repeated prefix
  (system/tools/conversation tail). The first call is always a cache write;
  benefits show on subsequent calls within the TTL. The full history is still
  sent either way. No effect on non-Claude backends.

## Still not resolved?

Please open an issue on the repository with:

1. Full output of `agent-cli doctor`
2. `cargo --version` and `rustc --version`
3. Your config file (with API keys redacted)
4. The command you ran and the error message you saw