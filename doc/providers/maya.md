# Maya Backend

Project Maya is an open-source **local inference engine**. It started from
[Strata](strata.md), runs several open-weight models on your own hardware, and serves
them behind an **OpenAI-compatible API**. In agent-cli it connects through the same
Chat Completions wire as the `codex` backend, with **no API key** by default.

- Repository: <https://github.com/mw00/project-maya> (MIT license; a few of its engines
  and the models have licenses of their own, listed in its `LICENSES.md`)
- Models, hardware and operating systems: see its README

This page rests on the code of agent-cli and on Maya's documents and source, read in
December 2026. The backend has not been tried with a running Maya.

## Prerequisites

- Install and start Maya: `./setup.sh` on Linux, `START-MAYA.bat` on Windows. Its web
  page opens at `http://127.0.0.1:8080` when the server is ready.
- **The server must be running before the first prompt.** agent-cli does not check it at
  startup; a server that is down gives a connection error on the first request.

## Configuration

```toml
[provider]
kind = "maya"
```

That is the whole configuration. Keys that are not set get these defaults:

| Key | Default | Notes |
|-----|---------|-------|
| `base_url` | `http://127.0.0.1:8080/v1` | Maya's default address |
| `model` | `maya` | Any name works: Maya answers with the model it has loaded and does not read the name in the request. Choose the model in Maya |
| `api_key_env` | *(none)* | **No `Authorization` header is sent** |

A `[provider.maya]` section overrides them one by one:

```toml
[provider]
kind = "maya"

[provider.maya]
model    = "maya"
base_url = "http://127.0.0.1:8080/v1"
# request_timeout_secs = 1800   # default 900; for long prompts on slow hardware
# temperature          = 0.7    # not sent when unset
```

Only `[provider.maya]` is read, never `[provider.codex]` or `[provider.strata]`. The
backend is shown as `maya` in the startup banner, `/list`, `providers` and in
the errors that the server answers with. If the request gets no answer, for example
because the connection is refused, the message is `http error: …` without the name.

### Beside Strata: the same port

Maya and Strata both use port 8080 by default. To run both, start one of them on another
port and set its `base_url`. For Maya, `./maya.sh --port 8081` and:

```toml
[provider]
kind = "maya"

[provider.maya]
base_url = "http://127.0.0.1:8081/v1"
```

If only one of them runs, `kind = "maya"` also reaches a Strata on that port, and the
reverse. agent-cli does not notice the difference.

### With a key

Maya listens on the local machine only and asks for no key by default. `--host 0.0.0.0`
opens it to the network; Maya's documents say to set `--api-key` with it. Put the same
key into an environment variable and name the variable:

```toml
[provider]
kind = "maya"

[provider.maya]
base_url    = "http://192.168.1.20:8080/v1"   # sample: the machine Maya runs on
api_key_env = "MAYA_API_KEY"                  # name of the variable, not the key
```

The key is then sent as `Authorization: Bearer`. If the variable is not set or empty, the backend
does not start (`env var MAYA_API_KEY not set`), and no request goes out without the key.
The connection is plain HTTP, so the key and the prompts cross the network unencrypted.

## Supported Features

| Feature | Support | Notes |
|---------|---------|-------|
| Streaming | ✓ | SSE with `[DONE]` |
| Tool use | ✓ | OpenAI function calling; how well it works depends on the model |
| Thinking | ✗ | agent-cli does not show the reasoning of the model on this wire |
| Images / vision | ✗ | agent-cli sends text only |

## Verification

```bash
curl -s http://127.0.0.1:8080/v1/models   # the model Maya has loaded
agent-cli doctor                          # settings and connection
# 5-stage smoke test, in a checkout of the source:
cargo test --test selftest -- --provider maya
```

`doctor` checks the `kind` of the configuration, or the one given with `--provider`.
Stages 1 and 5 of the [smoke test](../usage.md#smoke-test) need the server; stages 2–4 do not.

## Known Limitations

- `request_timeout_secs` (default 900 s) bounds the whole exchange, reading the prompt
  included.
- Maya's Responses API (`/v1/responses`) and its Anthropic-compatible endpoint
  (`/v1/messages`) are not used.
- An answer that ends with the finish reason `length` (output limit, or the context
  window is full) is reported as `[provider.maya] length: the answer was cut off …`. The
  prompt then counts as failed, and `one-shot` exits 1. A tool call cut in half is not
  run; complete ones run, and the turn goes on.
- If the stream ends without a finish reason and without `[DONE]`, its tool calls may be
  incomplete. None is run, and the prompt fails with
  `[provider.maya] the stream ended before the answer was complete`.
- An error that the server reports in the middle of an answer fails the prompt with
  `[provider.maya] error: …`, and none of its tool calls run.
- A tool call whose arguments are not valid JSON is not run. The model gets an error as
  its result and can call again.

## Troubleshooting

| Symptom | Cause | Fix |
|---------|-------|-----|
| Connection error on the first prompt | Maya is not running, or it uses another port | Start it, or correct `base_url` |
| `env var <NAME> not set` | `api_key_env` names a variable that is not set or empty | Set the variable, or remove `api_key_env` if Maya has no key |
| `HTTP 401`, `missing or wrong API key` | Maya was started with `--api-key` | Set `api_key_env` as above, and check the key |
| `HTTP 404` | `/v1` is missing in `base_url` | Use `http://127.0.0.1:8080/v1` |
| `HTTP 503` | Maya is starting, loading a model or updating | Wait and send the prompt again; agent-cli does not repeat it |
| `maximum context length is … tokens` | The conversation does not fit the context Maya was set up with | `/clear`, or a larger context in Maya (`--context`) |
| Another model answers than expected | Strata or another server is on that port, or Maya has another model loaded | Look at `GET /v1/models` |
