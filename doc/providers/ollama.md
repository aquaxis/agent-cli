# Ollama Backend

This backend uses a local or cloud [Ollama](https://ollama.com) server. It is one of agent-cli's **mandatory verification targets** (alongside `claude`).

## Prerequisites

- Install Ollama (see the official README)
- For local use, start the server with `ollama serve`
- For cloud models, ensure the corresponding backend is running

## Configuration

```toml
[provider]
kind = "ollama"

[provider.ollama]
model    = "glm-5.3-flash:cloud"
base_url = "http://127.0.0.1:11434"
```

No API key is required (setting `api_key_env` has no effect).

## Recommended Models

The mandatory verification target is **`glm-5.3-flash:cloud`**. Any model visible in `ollama list` can be specified using the same format.

```bash
ollama pull glm-5.3-flash:cloud      # cloud version
ollama pull llama3.1:8b        # local model example
```

## Supported Features

| Feature | Support | Notes |
|---------|---------|-------|
| Streaming | ✓ | NDJSON |
| Tool use | ✓ (model-dependent) | Only works with `tools`-capable models |
| Thinking | ✓ (model-dependent) | Renders NDJSON `message.thinking` as `[thinking]`. Works with `glm-5.3-flash:cloud` etc. |

`Capabilities` statically returns `tool_use=true` / `thinking=true`, but if the server or model does not support these features, tool calls or thinking output may not be produced (or may be silently ignored).

### Controlling Thinking Display

When a thinking-capable model like `glm-5.3-flash:cloud` returns the `message.thinking` field, agent-cli renders it as `ProviderEvent::Thinking` with a `[thinking]` prefix in the REPL (emission order: `Thinking` → `Text` → `ToolUse`, consistent with Anthropic convention). Display mode is controlled via `[ui] show_thinking`:

| Setting | Behavior |
|---------|----------|
| `"collapsed"` (default) | Truncate each thinking delta to "first 80 chars + `...`" on one line |
| `"expanded"` | Print full thinking text as it arrives |
| `"hidden"` | Suppress thinking output entirely |

If thinking output is noisy, set `[ui] show_thinking = "hidden"`. See [`doc/config.md`](../config.md) §8 "UI Display Mode" for details. The interactive start shows no thinking, whatever the setting.

## Errors in the Middle of an Answer

If the server reports an error after the answer has begun, the prompt fails with `[provider.ollama] error: ...`, and none of the tool calls of that answer runs. What has arrived of the text stays visible.

## Verification

```bash
ollama serve &
# both check the config's provider.kind, or the one of --provider
agent-cli doctor --provider ollama
cargo test --test selftest -- --provider ollama   # smoke test, in a checkout of the source
```

If `doctor`'s `provider conn` step shows `OK (stream initiated)`, connectivity is healthy. Cloud-routed models (`*:cloud` tags) may have cold-start delays; the connectivity timeout is set to 60 seconds.

## Retrying Transient Failures

`ollama` is the only backend that retries. A transient failure — HTTP 429 / 500
/ 502 / 503 / 504, a body reporting the model as overloaded or asking to retry,
a request timeout, or a connection error — is retried with exponential backoff
before the error surfaces. Only the initial request is retried; a response
stream that has already started is not.

```toml
[provider.ollama]
max_retries = 3   # default; 0 disables retrying
```

## Proxy / Remote Host

If Ollama runs on a different host:

```toml
[provider.ollama]
base_url = "http://gpu-server.local:11434"
```

## Known Limitations

- `tool_calls` JSON formats may vary between models. If errors occur, retry without tools.
- Large models may exceed the HTTP client timeout, which covers the whole request including streaming. The default is 900 seconds; raise it with `[provider.ollama] request_timeout_secs`. For long-generation scenarios, also review `[tools.bash] timeout_ms`.
- An answer that ends with `done_reason` `length` (output limit, or the context window is full) is reported as `[provider.ollama] length: the answer was cut off …`. The prompt then counts as failed, and `one-shot` exits 1. Tool calls in it run, and the turn goes on.

## Troubleshooting

| Symptom | Cause | Fix |
|---------|-------|-----|
| `connection refused` | Server not running | `ollama serve` |
| `model 'X' not found` | Model not pulled | `ollama pull X` |
| Tools not called | Model does not support tools | Switch to a tools-capable model |
| Slow response | Model is large / no GPU | Use a lighter model or switch to a GPU environment |