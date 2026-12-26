# Claude Backend

This backend uses the Anthropic Claude API (Messages, SSE). It is the reference implementation for `agent-cli`, supporting thinking, tool_use, and streaming.

## Prerequisites

- Issue an API key from the Anthropic console
- Set the API key as an environment variable (default: `ANTHROPIC_API_KEY`)

## Configuration

The generated configuration selects [`claude-cli`](./claude-cli.md). For this backend,
set `kind`, or start with `agent-cli run --provider claude`.

```toml
[provider]
kind = "claude"

[provider.claude]
api_key_env  = "ANTHROPIC_API_KEY"
model        = "claude-opus-5-5"
base_url     = "https://api.anthropic.com"   # usually leave as-is
thinking     = true                           # enable thinking blocks
prompt_cache = false                          # opt-in; see "Prompt Caching"
# max_tokens = 32000                          # output limit; see "Output Limit"
```

## Output Limit

`max_tokens` is the most output tokens of one answer, thinking included. Without
the key it is 32000 (4096 for models before Claude 3.7). It must not exceed the
maximum of the model, or the API refuses the request.

An answer that reaches the limit is reported with a message that begins with
`[provider.claude] max_tokens: the answer was cut off at`. The message is not part
of the answer and is not sent to the model. The prompt then counts as failed, and
`one-shot` exits 1; what the model had written is shown all the same. A tool call
that the limit cut in half is not run; the message names it. If the answer also
has complete tool calls, they run and the turn goes on. An answer that fills the
model's context window is reported in the same way.

A tool call of a complete answer whose input is not valid JSON is not run either. The
model gets an error as its result and can call again.

If the stream ends without a stop reason, its tool calls may be incomplete. None is
run, and the prompt fails with
`[provider.claude] the stream ended before the answer was complete`.

## Refused Requests

The API can decline a request, or stop an answer halfway (stop reason `refusal`).
The turn then fails with `[provider.claude] refusal: the request was declined`,
followed by the category and the explanation if the API gives them. No tool call of
such an answer runs. The API may go on refusing while the declined prompt is in the
conversation: use `/clear`, then put the request differently.

## Thinking and Temperature

With `thinking = true` (the default) the request asks for thinking in the form the
model takes:

| Model | Sent |
|-------|------|
| Claude 4.6 and later | `thinking: {type: "adaptive", display: "summarized"}`: the model decides how much to think, and a summary comes back |
| Claude 3.7 to 4.5, and models of other makers behind a compatible server | `thinking: {type: "enabled", budget_tokens: 1024}`; left out if `max_tokens` is 1024 or less |
| Claude before 3.7 | nothing |

With `thinking = false`, thinking is switched off where the model allows it:

| Model | Sent |
|-------|------|
| Claude Opus 5, Sonnet 5, Haiku 5.5 | `thinking: {type: "disabled"}` |
| Claude Sonnet 5.5 | `thinking: {type: "between_tools"}`: no thinking before the answer, but short notes between tool calls |
| Claude Fable and Mythos, Opus 5.5, Opus 5.6, Sonnet 5.6 | nothing: they always think and refuse the switch |
| Claude before 5, and models of other makers | nothing: Claude before 5 thinks only when asked |

A warning in the log output names a Claude model that may think although
`thinking = false`. It also appears for a newer model that agent-cli does not know.

While a turn runs tools, the model's thinking blocks are sent back unchanged with
its tool calls, as the API requires. They are left out once the turn is over, or if
the conversation before them has changed. They are kept in memory only.

Claude 4.7 and later models refuse a `temperature`, and the earlier ones refuse it
together with thinking. In these cases a configured `temperature` (also one of a
persona) is not sent, and a warning says so in the log output.

## Prompt Caching (opt-in)

Set `prompt_cache = true` to add Anthropic `cache_control: {type:"ephemeral"}`
breakpoints to the system prompt, the last tool definition, and the last
message's last content block (≤ 3 of Anthropic's 4 allowed). The repeated
prefix is then served from Anthropic's prompt cache (≈ 5-minute TTL) instead of
being reprocessed each turn — the full history is still sent, just cheaper and
faster on cache hits. Default is `false` (request body identical to before).
See [`doc/config.md`](../config.md) §11.1.

## Recommended Models

| Use case | Model |
|----------|-------|
| Reasoning-focused / code generation | `claude-opus-5-5` |
| Balanced | `claude-sonnet-4-6` |
| Lightweight / fast | `claude-haiku-4-5-20251001` |

Check the Anthropic console for currently available models.

## Supported Features

| Feature | Support | Notes |
|---------|---------|-------|
| Streaming | ✓ | SSE |
| Tool use | ✓ | Native Anthropic `tool_use` / `tool_result` blocks |
| Thinking | ✓ | Displayed with `[thinking]` header. Controlled via `ui.show_thinking` |
| Prompt caching | ✓ (opt-in) | `prompt_cache = true`; `cache_control` on system / tools / tail |

## Verification

```bash
export ANTHROPIC_API_KEY="sk-ant-..."
# doctor uses config's provider.kind; to check claude,
# set kind = "claude" in the config file or pass a dedicated config
agent-cli doctor                 # when config file has claude
agent-cli --config ./claude.toml doctor

# selftest can override with --provider
agent-cli selftest --provider claude
```

`doctor` provides a pass/fail summary; `selftest` runs 5 stages (Provider / bash tool / IPC / subprocess startup / subprocess AI response). Both exit code 0 means the backend is healthy.

## Proxy / Compatible Server

To use a corporate proxy or Anthropic-compatible gateway, override `base_url`:

```toml
[provider.claude]
base_url = "https://proxy.example.com/anthropic"
```

## Known Limitations

- A response may exceed the HTTP client timeout, which covers the whole request including streaming. The default is 900 seconds; raise it with `[provider.claude] request_timeout_secs`. Tool-side timeouts (`[tools.bash] timeout_ms`) are separate and apply per command.
- `thinking_delta` output is rendered line-by-line, which may affect readability depending on terminal width. The default `[ui] show_thinking = "collapsed"` (first 80 chars + first line) is generally the best choice. Use `"hidden"` to suppress entirely, or `"expanded"` for debugging. See [`doc/config.md`](../config.md) §8 "UI Display Mode" for details. The interactive start shows no thinking, whatever the setting.

## Troubleshooting

| Symptom | Cause | Fix |
|---------|-------|-----|
| `env var ANTHROPIC_API_KEY not set` | Environment variable not set | `export ANTHROPIC_API_KEY=...` |
| `HTTP 401` | Key expired or incorrect | Re-issue from the official console |
| `HTTP 429` | Rate limiting | Reduce request pace |
| `max_tokens: the answer was cut off at …` | The output limit, which includes thinking | Raise `[provider.claude] max_tokens` |
| `refusal: the request was declined …` | The API declined the request | `/clear`, then put the request differently; see "Refused Requests" |