# OpenCode Backend

This backend talks to [OpenCode](https://opencode.ai) in one of two modes,
selected automatically by **API-key presence**:

- **Local mode** (no resolved API key) — a running `opencode serve` reached
  over its native session API: `POST /session` → `POST /session/:id/message`
  (synchronous JSON). Default `base_url` `http://127.0.0.1:4096`.
- **Cloud mode** (API key resolved) — OpenCode Zen, an OpenAI-compatible
  endpoint `POST {base_url}/chat/completions` (SSE, `[DONE]`,
  `Authorization: Bearer`). Default cloud `base_url` `https://opencode.ai/zen/v1`.

Cloud requests also carry a stable **`x-opencode-session`** id and a
`User-Agent: agent-cli/<version>`. The Go endpoints **require** the session
header — without it they answer `HTTP 400 MissingSessionID` and never reach a
model. See [Session id](#session-id-x-opencode-session) below.

## Prerequisites

- **Local:** install OpenCode and run `opencode serve` (listens on
  `http://127.0.0.1:4096` by default). No API key needed.
- **Cloud:** an OpenCode Zen account; copy your API key and set it as an
  environment variable (conventionally `OPENCODE_API_KEY`).

## Configuration

### Convenience: `kind = "opencode-go"`

If you have an **OpenCode Go** subscription, set `kind = "opencode-go"` instead of
`kind = "opencode"`. This auto-populates the Go-specific defaults
(`base_url`, `api`, `model`, `api_key_env`) so you only need:

```toml
[provider]
kind = "opencode-go"

[provider.opencode]
api_key_env = "OPENCODE_API_KEY"
```

This is equivalent to:

```toml
[provider]
kind = "opencode"

[provider.opencode]
base_url    = "https://opencode.ai/zen/go/v1"
api         = "openai"
api_key_env = "OPENCODE_API_KEY"
model       = "qwen3.8-max"
```

You can still override individual defaults by setting them explicitly in
`[provider.opencode]`. The local values of the generated config file
(`base_url = "http://127.0.0.1:4096"`, `model = "claude-sonnet-4-5"`) do not count
as set here, since neither works with the Go endpoint. Using `kind = "opencode-go"` also works with
`--provider opencode-go` on the command line.

**The Go catalogue is open-weight models only.** No `claude-*` id is served on
`https://opencode.ai/zen/go/v1` — those live on `https://opencode.ai/zen/v1`.
List what an endpoint actually serves with `GET {base_url}/models`; an id it
does not serve comes back as `ModelError`. The default above was served at the
time of writing, but the catalogue is the vendor's and changes.

### Session id (`x-opencode-session`)

OpenCode asks clients to send a **stable session id per conversation** so it can
route requests and reuse its prompt cache, and the Go endpoints enforce it:

```
HTTP 400
{"type":"error","error":{"type":"MissingSessionID","message":"Error from
provider (Console Go): Request is missing x-opencode-session and cannot be
routed efficiently."}}
```

`agent-cli` generates one `ses_<ulid>` per agent process and sends it on every
cloud request — stable across the turns of a conversation, distinct between
agents, and not reset by `/clear` (it is a routing key, not conversation
state). Nothing needs configuring. To pin one id across restarts:

```toml
[provider.opencode]
session_id = "ses_my_stable_id"
```

This is unrelated to `persistent_session`, which is a session on a **local**
`opencode serve` (see below); local-mode requests carry no session header.

### Local mode:

```toml
[provider]
kind = "opencode"

[provider.opencode]
base_url = "http://127.0.0.1:4096"
model    = "claude-sonnet-5-5"        # a model your opencode instance serves
# persistent_session = true           # opt-in; see below
```

Cloud mode (OpenCode Zen) — set `api_key_env`; presence switches to cloud:

```toml
[provider.opencode]
base_url    = "https://opencode.ai/zen/v1"
api_key_env = "OPENCODE_API_KEY"
model       = "claude-sonnet-5-5"
```

## Cloud Wire Format — `api` (OpenAI vs Anthropic compatible)

OpenCode Zen exposes both an OpenAI-compatible and an Anthropic-compatible
surface (including the "go" endpoints). Select which one agent-cli uses with
`api` (cloud mode only; default `"openai"`):

| `api` | Endpoint | Parser |
|-------|----------|--------|
| `"openai"` (default) | `{base_url}/chat/completions` | OpenAI SSE (`[DONE]`) |
| `"anthropic"` | `{base_url}/messages` | Anthropic SSE (reuses the Claude parser) |

Pair it with the matching `base_url`. Example — Anthropic-compatible "go"
endpoint:

```toml
[provider.opencode]
base_url    = "https://opencode.ai/zen/go/v1"   # → POST .../zen/go/v1/messages
api         = "anthropic"
api_key_env = "OPENCODE_API_KEY"
model       = "minimax-m3.1-flash"                     # a model the endpoint serves
```

OpenAI-compatible "go" endpoint: same but `api = "openai"` (or omit) →
`POST https://opencode.ai/zen/go/v1/chat/completions`. The API key is sent as
`Authorization: Bearer` (and, for the Anthropic path, also `x-api-key` +
`anthropic-version`) for gateway compatibility. Always use a model id the
endpoint actually serves (check `{base_url}/models`); an unknown model returns
a `ModelError`.

With `api = "anthropic"`, `max_tokens` in `[provider.opencode]` is the most output
tokens of one answer (default 32000; 4096 for Claude models before 3.7). Set it if
the model allows less. With `api = "openai"` the key is not sent.

An answer that was cut off at a limit is reported with a message that begins with
`[provider.opencode] max_tokens:` (`api = "anthropic"`) or
`[provider.opencode] length:` (`api = "openai"`). The message is not part of the
answer. The prompt then counts as failed, and `one-shot` exits 1. A tool call cut in
half is not run; complete ones run, and the turn goes on. An answer that the
service refuses or withholds is an error (`refusal:` or `content_filter:`), and none
of its tool calls run.

A tool call whose arguments are not valid JSON is not run. The model gets an error
as its result and can call again. If the stream ends before the service says that the
answer is complete, its tool calls may be incomplete. None is run, and the prompt
fails with
`[provider.opencode] the stream ended before the answer was complete`. An error that
the service reports in the middle of an answer fails the prompt as well.

With `api = "anthropic"` a configured `temperature` is not sent to Claude 4.7 and
later, which refuse it; a warning in the log output says so.

agent-cli does not ask for thinking on this wire. If a model thinks by itself, its
thinking blocks are sent back with its tool calls while the turn runs tools.

## Supported Features

| Feature | Support | Notes |
|---------|---------|-------|
| Streaming | ✓ | Cloud: SSE. Local: synchronous reply surfaced as an event stream |
| Tool use | ✓ cloud / ✗ local | Cloud forwards tool specs in the format of `api`. Local v1 does not forward tool specs (OpenCode session-API tool schema unconfirmed) |
| Thinking | ✓ cloud (model-dependent) / ✗ local | Cloud: for models that send `reasoning_content`, or thinking blocks with `api = "anthropic"` |
| Persistent session | ✓ (opt-in, local only) | `persistent_session = true`; see below |

## Persistent Session (opt-in, local mode only)

By default local mode creates an ephemeral OpenCode session **per turn** and
re-flattens the whole conversation into it. With:

```toml
[provider.opencode]
persistent_session = true
```

agent-cli instead creates one session, caches its `session_id`, and on each
turn sends only the **new** user/tool turns (the server retains prior context).
The session is recreated when the conversation history is cleared (`/clear`) or
the system prompt changes; a stale-session server error (404/400/410) triggers
one transparent recreate + resend. A new session is given the whole conversation
agent-cli holds, so nothing is lost with the old one. Ignored in cloud mode. See
[`doc/config.md`](../config.md) §11.2.

## Verification

```bash
# Local: start the server first
opencode serve &
agent-cli --config ./opencode.toml doctor
# In a checkout of the source:
cargo test --test selftest -- --config ./opencode.toml --provider opencode
```

`doctor` gives a pass/fail summary; the [smoke test](../usage.md#smoke-test) runs 5 stages. Exit code 0
means the backend is healthy.

## Known Limitations

- **Local tool use:** agent-cli tool specs are not forwarded to a local
  `opencode serve` in v1 (the session-API tool schema is unconfirmed). Use
  cloud mode if you need the model to call agent-cli's tools.
- **Persistent session dual-state:** with `persistent_session = true`, both
  agent-cli (history) and the OpenCode server (session) hold conversation
  state. Resets on `/clear` / system-prompt change keep them aligned; the
  one-shot stale-session retry covers server restarts.
- Conversation continuity in non-persistent local / cloud mode relies on
  agent-cli replaying full history each turn (the APIs are stateless).

## Troubleshooting

| Symptom | Cause | Fix |
|---------|-------|-----|
| `HTTP 400 MissingSessionID` | The endpoint requires `x-opencode-session`, which older agent-cli builds did not send | Upgrade agent-cli. A pinned id can be set with `session_id` |
| `ModelError: Model ... is not supported` (arrives as 401) | The id is not in that endpoint's catalogue — e.g. a `claude-*` model on the Go endpoint | Pick an id from `GET {base_url}/models`. Ignore any "API key invalid" hint on this one; the `detail:` body is authoritative |
| Connection refused (local) | `opencode serve` not running | Start the server; verify `base_url` / port |
| `HTTP 401` (cloud) | Key missing/expired | Set/refresh the `api_key_env` variable |
| Every request fails although the cloud address is in `base_url` | The variable named by `api_key_env` is not set, so the address is taken for a local `opencode serve` (also with `opencode-go`) | Set the variable |
| Unexpectedly using cloud | `api_key_env` resolves to a value | Unset it (or omit) for local mode |
| Model not found | `model` not served by your endpoint | Set `model` to one the local server / Zen serves |
