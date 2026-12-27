# CoralBricks Backend

[CoralBricks](https://www.coralbricks.ai) is a **hosted service** that runs open-weight
models behind an **OpenAI-compatible API**. In agent-cli it connects through the same
Chat Completions wire as the `codex` backend.

**Your prompts go to a third party and are billed.** That includes what the tools
return, such as the content of files that the model reads. How long the service keeps
them depends on the retention setting of your account; see its
[documentation](https://www.coralbricks.ai/docs.md) and
[privacy policy](https://www.coralbricks.ai/privacy).

This page rests on the code of agent-cli and on the documents and the model list of the
service, read in December 2026. A short answer from the default model was checked with
the real service on 2026-12-28; a tool call was not.

## Prerequisites

- Create a key at <https://www.coralbricks.ai/api-keys>. The service works with prepaid
  credit.
- Set it as an environment variable:

```bash
export CORALBRICKS_API_KEY="..."
```

**The documents of CoralBricks call the variable `CORAL_API_KEY`.** If you have that one
already, name it with `api_key_env` as shown below. agent-cli does not look for it by
itself.

## Configuration

```toml
[provider]
kind = "coralbricks"
```

That is the whole configuration. Keys that are not set get these defaults:

| Key | Default | Notes |
|-----|---------|-------|
| `model` | `coralbricks/glm-5.4-value` | An id from the model list, see below |
| `base_url` | `https://inference.coralbricks.ai/v1` | |
| `api_key_env` | `CORALBRICKS_API_KEY` | Name of the variable, not the key itself |

A `[provider.coralbricks]` section overrides them one by one:

```toml
[provider]
kind = "coralbricks"

[provider.coralbricks]
model       = "coralbricks/glm-5.4-value"
api_key_env = "CORAL_API_KEY"     # the name used in the documents of CoralBricks
# request_timeout_secs = 1800     # default 900
# temperature          = 0.7      # not sent when unset
```

A key is always needed. If the variable is not set, or empty, the backend does not start
(`env var CORALBRICKS_API_KEY not set`), and nothing is sent.

Only `[provider.coralbricks]` is read, never `[provider.codex]` or the section of another
backend, so no key of another service is sent to CoralBricks. The backend is shown as
`coralbricks` in the startup banner, `/list`, `providers`, `selftest` and in the errors
that the service answers with. If the request gets no answer, for example because the
connection is refused, the message is `http error: …` without the name.

## Models

List what is served:

```bash
curl -s https://inference.coralbricks.ai/v1/models
```

The list was readable without a key at the time of writing. Take the `id` as it stands
there, with the prefix `coralbricks/`. `capabilities.tools` says whether a model can call
tools, which agent-cli needs for its work. The list belongs to the service and changes;
a model that it has retired is answered with `HTTP 404`.

Ids that end in `-value` are the cheaper tier. According to the service, their requests
can wait up to 2 minutes for a free slot when capacity is tight, and then fail with
`HTTP 503` and the code `overloaded`. The default model is one of them. If that happens
often, choose a model without `-value`.

## Supported Features

| Feature | Support | Notes |
|---------|---------|-------|
| Streaming | ✓ | SSE with `[DONE]` |
| Tool use | ✓ | OpenAI function calling, for models that support it |
| Thinking | ✗ | agent-cli does not ask for reasoning on this wire and does not show it |
| Images / vision | ✗ | agent-cli sends text only |

## Verification

```bash
agent-cli doctor                            # settings, key and connection
agent-cli selftest --provider coralbricks   # 5-stage smoke test
```

`doctor` checks the `kind` of the configuration; `--provider` does not change it.
Both send short requests to the service, which are billed. `agent-cli providers` shows
whether the variable is set and sends nothing.

`doctor` gives up if the response has not begun after 60 seconds. A `-value` model that
waits for a slot can exceed that although the settings are right. Stage 1 of `selftest`
waits for the response as long as `request_timeout_secs` allows; its limit of 60 seconds
covers only the reading of the answer after that. Stage 5 waits 90 seconds for an answer.

## Known Limitations

- agent-cli does not repeat a failed request, also not after `HTTP 429` or `HTTP 503`.
- `request_timeout_secs` (default 900 s) bounds the whole exchange.
- The Responses API, the Anthropic-compatible endpoint, background mode and
  `reasoning_effort` of the service are not used.
- An answer that ends with the finish reason `length` (output limit, or the context
  window is full) is reported as `[provider.coralbricks] length: the answer was cut off …`.
  The prompt then counts as failed, and `one-shot` exits 1. A tool call cut in half is
  not run; complete ones run, and the turn goes on.
- If the stream ends without a finish reason and without `[DONE]`, its tool calls may be
  incomplete. None is run, and the prompt fails with
  `[provider.coralbricks] the stream ended before the answer was complete`.
- An error that the service reports in the middle of an answer fails the prompt with
  `[provider.coralbricks] error: …`, and none of its tool calls run.
- A tool call whose arguments are not valid JSON is not run. The model gets an error as
  its result and can call again.
- An answer that the service refuses or withholds is an error (`refusal:` or
  `content_filter:`), and none of its tool calls run.

## Troubleshooting

The codes are those in the documents of the service.

| Symptom | Cause | Fix |
|---------|-------|-----|
| `env var CORALBRICKS_API_KEY not set` | The variable is not set or empty, or your key is in `CORAL_API_KEY` | Set the variable, or `api_key_env = "CORAL_API_KEY"` |
| `HTTP 401`, `invalid_api_key` | The key is wrong or was revoked. A new key can take about 30 seconds to work | Check the key, or create a new one |
| `HTTP 404`, `model_not_accepted` or `model_retired` | The service does not serve this `model` | Take an id from the model list |
| `HTTP 429`, `insufficient_credits` | The prepaid credit is used up. The hint of agent-cli speaks of a rate limit here; the `detail` line is right | Add credit |
| `HTTP 429`, `rate_limit_exceeded` or `concurrency_limit` | Too many requests for the key or the account, for example from several agents | Wait, or run fewer agents at once |
| `HTTP 503`, `overloaded` | No free capacity, mostly with `-value` models | Send the prompt again later, or choose a model without `-value` |
