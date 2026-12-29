# Codex (OpenAI) Backend

This backend uses the OpenAI Chat Completions API (streaming, function calling). The name "codex" is the internal `kind` in agent-cli and does not refer to OpenAI's legacy Codex model.

## Prerequisites

- Issue an API key from an OpenAI account
- Set it as an environment variable (default: `OPENAI_API_KEY`)

## Configuration

```toml
[provider]
kind = "codex"

[provider.codex]
api_key_env = "OPENAI_API_KEY"
model       = "gpt-5.6-terra"
base_url    = "https://api.openai.com/v1"
```

## Recommended Models

Choose from OpenAI's official model list; approximate guidance:

| Use case | Example |
|----------|---------|
| Reasoning / code | `gpt-5.6-terra` |
| General chat | `gpt-4o` series |
| Lightweight | `gpt-4o-mini` series |

Changing `base_url` allows operation with OpenAI-compatible gateways, enterprise proxies, or Azure OpenAI endpoints.

## Supported Features

| Feature | Support | Notes |
|---------|---------|-------|
| Streaming | ✓ | SSE |
| Tool use | ✓ | Normalizes function calling to `ProviderEvent::ToolUse` |
| Thinking | ✗ | Not supported (`Capabilities::thinking=false`) |

## Verification

```bash
export OPENAI_API_KEY="sk-..."
# both check the config's provider.kind, or the one of --provider
agent-cli doctor --provider codex
cargo test --test selftest -- --provider codex   # smoke test, in a checkout of the source
```

## Known Limitations

- Models that do not support function calling may not produce tool invocations. Use a function-calling model such as `gpt-5.6-terra` or the `gpt-4o` series.
- If the stream ends without a finish reason and without `[DONE]`, its tool calls may be incomplete. None is run, and the prompt fails with `[provider.codex] the stream ended before the answer was complete`.
- An error that the service reports in the middle of an answer fails the prompt with `[provider.codex] error: …`, and none of its tool calls run.
- A tool call whose arguments are not valid JSON is not run. The model gets an error as its result and can call again.
- An answer that ends with the finish reason `length` (output limit, or the context window is full) is reported as `[provider.codex] length: the answer was cut off …`. The prompt then counts as failed, and `one-shot` exits 1. A tool call cut in half is not run; complete ones run, and the turn goes on.
- An answer that the service refuses or withholds is an error (`refusal:` or `content_filter:`), and none of its tool calls run.

## Troubleshooting

| Symptom | Cause | Fix |
|---------|-------|-----|
| `env var OPENAI_API_KEY not set` | Not set or empty | `export OPENAI_API_KEY=...`, or remove `api_key_env` if the server at `base_url` needs no key |
| `HTTP 401` | Key expired or organization restriction | Try a different API key |
| Incomplete response | Model does not support function calling | Change model |