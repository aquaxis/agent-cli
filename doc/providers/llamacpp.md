# llama.cpp Backend

This backend uses the OpenAI-compatible API (`/v1/chat/completions`) provided by a [llama.cpp](https://github.com/ggerganov/llama.cpp) server. It is built the way a [provider of your own](../config.md#a-provider-of-your-own-configured-providers) is — the `kind = "llama.cpp"` section with the defaults of the table laid over what it leaves unset — and rides the Chat Completions wire of the `codex` backend, so a `base_url` ending in `/v1` is used as it is (an address without a path gets the `/v1`).

## Prerequisites

- Build and start a llama.cpp server:
  ```bash
  ./llama-server --port 8080 -m /path/to/model.gguf --jinja
  ```
- OpenAI-compatible options (`--jinja` etc., build flags for tool support) must be enabled

## Configuration

In the config file, quote `"llama.cpp"` because the TOML key contains a dot (`.`).

```toml
[provider]
kind = "llama.cpp"

[provider."llama.cpp"]
model    = "default"
base_url = "http://127.0.0.1:8080"
api_key_env = "LLAMACPP_API_KEY"   # optional; only for Bearer-auth builds
```

Keyless unless the section names a variable. One it names has to hold a key: a
variable that is not set or empty stops the start
(`env var LLAMACPP_API_KEY not set`), the way a configured provider's variable
behaves.

## Sampling Parameters

The generation knobs you would pass on the `llama-cli` / `llama-server` command
line can be set in config; agent-cli forwards each one into the
`/v1/chat/completions` request body. Every field is **optional** — omit it and
the llama.cpp server applies its own default, so a config without any of these
behaves exactly as before.

```toml
[provider."llama.cpp"]
model    = "default"
base_url = "http://127.0.0.1:8080"
max_tokens     = 1024   # -n / --n-predict : max tokens to generate
temperature    = 0.2    # --temp
top_k          = 80     # --top-k
top_p          = 0.95   # --top-p
min_p          = 0.05   # --min-p
repeat_penalty = 1.05   # --repeat-penalty
repeat_last_n  = 64     # --repeat-last-n
seed           = 0      # --seed (reproducibility)
```

| Config key | `llama-cli` flag | Server field | Type |
|------------|------------------|--------------|------|
| `max_tokens` | `-n` / `--n-predict` | `max_tokens` | integer |
| `temperature` | `--temp` | `temperature` | float |
| `top_k` | `--top-k` | `top_k` | integer |
| `top_p` | `--top-p` | `top_p` | float |
| `min_p` | `--min-p` | `min_p` | float |
| `repeat_penalty` | `--repeat-penalty` | `repeat_penalty` | float |
| `repeat_last_n` | `--repeat-last-n` | `repeat_last_n` | integer |
| `seed` | `--seed` | `seed` | integer |

`top_k`, `min_p`, `repeat_penalty`, `repeat_last_n`, and `seed` are llama.cpp
extensions to the OpenAI schema; the llama.cpp server honors them on
`/v1/chat/completions`. The same keys work on any provider of your own with
`api = "openai"`, which sends them exactly as this kind does; see
[the configured-provider section of `doc/config.md`](../config.md#a-provider-of-your-own-configured-providers).
Apart from `max_tokens`, the one key of the set `claude` and `opencode` also
take, none of them reaches any other built-in kind.

## Supported Features

| Feature | Support | Notes |
|---------|---------|-------|
| Streaming | ✓ | SSE (OpenAI-compatible) |
| Tool use | ✓ (model-dependent) | `tool_calls` in the answer are run, several in one answer included. Needs `--jinja` and a model whose template has tools |
| Thinking | ✗ | Not supported |

## Verification

```bash
./llama-server --port 8080 -m model.gguf &
# both check the config's provider.kind, or the one of --provider
agent-cli doctor --provider llama.cpp
cargo test --test selftest -- --provider llama.cpp   # smoke test, in a checkout of the source
```

## Recommended Models

Any OpenAI-compatible chat model that runs on llama.cpp (e.g. `llama3`, `qwen2.5`, `gpt-oss`). For tool calling, choose a model with an included Jinja template.

## Known Limitations

- Even with the same OpenAI-compatible API, different servers may have slight differences in `tool_calls` format or role representation. If tools don't work, try setting `[tools] enabled` to empty and verify text-only responses first.
- Tool calling requires `--jinja` at server startup to work correctly.
- An answer that ends with the finish reason `length` (output limit, or the context window is full) is reported as `[provider.llama.cpp] length: the answer was cut off …`. The prompt then counts as failed, and `one-shot` exits 1. A tool call cut in half is not run; complete ones run, and the turn goes on.
- If the stream ends without a finish reason and without `[DONE]`, its tool calls may be incomplete. None is run, and the prompt fails with `[provider.llama.cpp] the stream ended before the answer was complete`.
- An error that the service reports in the middle of an answer fails the prompt with `[provider.llama.cpp] error: …`, and none of its tool calls run.
- A tool call whose arguments are not valid JSON is not run. The model gets an error as its result and can call again.

## Troubleshooting

| Symptom | Cause | Fix |
|---------|-------|-----|
| `connection refused` | Server not running | `./llama-server ...` |
| `env var <NAME> not set` at startup | `[provider."llama.cpp"]` names an `api_key_env` whose variable is unset or empty | Export the variable, or remove `api_key_env` for the keyless connection |
| Response is empty string only | Template not supported | Build / start with `--jinja` enabled |
| Tools not called | Model does not support function calling | Use a different model, or operate without tools |