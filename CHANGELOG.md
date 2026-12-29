# Changelog

This project follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) format and [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Fixed

- **Leaving the scrolled view no longer moves the caret within another writer's output.** The return to the live screen wrote the caret's position without the lock of the screen. It now takes that lock first and keeps it until the position is written.
- **With `[history] enabled = true`, a huge tool result among the kept messages no longer costs the summary just made.** The summary was dropped first and the tool result cut afterwards; now the tool result is cut first, and the summary is left out only if the history is still over `max_context_tokens`. One `[info]` line tells what became of the old messages, summarized or dropped with their real number; before, both could appear for the same messages.
- **The log names the reason when the request for the summary of the history is refused.** Only failures within the answer were logged.
- **`grep` refuses an unknown `output_mode` before it searches.** It read every file first and gave the error then. The description of `head_limit` the model gets now says what the option does: it limits the result lines, in `content` mode only.
- **With `[mcp]` servers configured, a wrong name in `agent_tools` that merely begins with `mcp` is reported at startup.** Only `mcp` and names that begin with `mcp__` wait for the first request, because the tools of the servers are known only then.

Docs updated: doc/config.md, doc/architecture.md, doc/troubleshooting.md.

## [0.84.0]

### Changed

- **The source is reorganised without changing behaviour: test code is separated from the program.** The unit tests and their helpers moved out of `src/` into `tests/unit/`, a tree that mirrors `src/`; a source file keeps only the line that names its test module. Long functions are divided into named steps. Apart from the two entries below, commands, configuration keys, defaults and output stay the same. In `example/config.example.toml` the comments of `[ui] logo_theme` and `logo_animation` have the form of the others, and the note on `temperature` says for which Claude models it is not sent. The usage text of `scripts/manual_acceptance.sh` names the option the script accepts, `--work-dir`.

### Fixed

- **An interactive session can no longer freeze at the end of a turn because two locks were taken in opposite orders.** The hand-over of the screen at the end of a turn took the lock of the pinned prompt's zone and then that of the screen, while the writers take them the other way round; when both met, each waited for the other for good. Both now take the screen first.

### Removed

- **`agent-cli selftest` is no longer a command of the program.** The five-stage smoke test is now a program of the source tree, which is not installed: `cargo test --test selftest -- [--provider <name>] [--config <path>]... [--bin <path>]` in a checkout. The stages, the `[selftest]` lines and the exit codes 0 and 1 stay; it tests the built program from outside, and with `--bin` an installed one. `cargo test` alone does not start it, because it asks the configured provider. With an installed agent-cli only, use `agent-cli doctor`. `scripts/manual_acceptance.sh` starts the new program.

Docs updated: README.md, README_ja.md, doc/usage.md, doc/architecture.md, doc/troubleshooting.md, doc/providers/, CONTRIBUTING.md, example/config.example.toml.

## [0.83.0]

### Changed

- **The startup logo plays the standard animation: the decode animation followed by the sweep animation, one after the other.** `[ui] logo_animation` now switches the animation on or off — `decode` (default) plays the standard sequence (decode, then sweep), `none` turns it off; an unknown name shows the default and `agent-cli doctor` names it. The other styles of the reference script (`glitch`, `flow`, `random`) are no longer selectable through the setting.

Docs updated: doc/usage.md, doc/config.md, README.md, README_ja.md.

## [0.82.0]

### Added

- **The startup logo is the framed `AGENT CLI` face of `agent-cli-logo.sh`.** The filled block face with its spark is gone. The logo is drawn in the layout that fits the terminal's width — both words side by side from 70 columns, one under the other from 48, the one-line form below that, and `>_ AGENT CLI` without a UTF-8 locale — coloured by a diagonal gradient of three stops and followed by the version as a tag line under it. The old width gate (one row too wide withheld the whole logo) is replaced by the layouts, under which a row never wraps. The session rows (`id`, `name`, `provider`, …) under the logo are unchanged.
- **`[ui] logo_theme` picks the colours of the startup logo.** `ocean` (default), `ember` or `matrix`, with the three stops of the reference script. The logo is drawn in true colour where the terminal has it (`COLORTERM` `truecolor` / `24bit`), the nearest of the 256 colours elsewhere, and without colour when the stream has none (`NO_COLOR`, `[ui] color = "never"`, a redirected stream). An unknown name shows the default and `agent-cli doctor` names it.
- **`[ui] logo_animation` picks the animation of the startup logo and input stays usable while it runs.** `decode` (default — noise that turns into the letters), `sweep` (a band of light), `glitch` (noise settling into the image), `flow` (the colours flow), `random` (one of the four at each start) or `none`. It plays only on a terminal with colour whose screen is wide and tall enough for the layout, with the caret hidden while it runs. The prompt is drawn under the logo at once: what you type is echoed in the prompt, `Enter` submits the line and the agent starts working before the animation ends, and a key does not end the animation. The frames are redrawn above the prompt and never land in its rows; frames and prompt repaints never mix. An unknown name shows the default `decode` and `agent-cli doctor` names it.

### Changed

- **The startup logo is no longer magenta and bold; it is coloured by `[ui] logo_theme`.** The rest of the output keeps the 16-colour scheme. `doc/usage.md` ("Colours on Screen", "The startup logo"), `doc/config.md`, `doc/architecture.md`, both READMEs and the example configuration are updated.

Docs updated: doc/usage.md, doc/config.md, doc/architecture.md, README.md, README_ja.md.

## [0.81.0]

### Added

- **Configured providers accept the `llama.cpp` sampling keys.** A `[provider.<name>]` section sends `max_tokens`, `temperature`, `top_k`, `top_p`, `min_p`, `repeat_penalty`, `repeat_last_n` and `seed` on the `api = "openai"` wire, each into the request body when it is written and none when it is not — the way `[provider."llama.cpp"]` has always worked. On `api = "anthropic"` the section's `max_tokens` reaches the request as `claude`'s does (the 32000 default when it is not written) and none of the other six is sent.

### Changed

- **`strata`, `maya`, `coralbricks` and `llama.cpp` are built by the same code as a provider configured in a section of your own.** `Config::resolve_kind` answers for the four out of one table of defaults in `src/config.rs` (wire, model, address, key variable — and for `llama.cpp` its rule for the address), `ai/configured.rs` carries each section into the constructor of the wire it speaks, and the sampling keys ride that wire in `CodexProvider`. `src/ai/llamacpp.rs` and its `LlamaCppProvider` are gone. `kind = "strata"` alone gives the same defaults and the same requests as before, each of the four keeps its kind name everywhere it is displayed, and the other built-in kinds send what they sent before. Two things change for `llama.cpp`: a `base_url` ending in `/v1` is no longer doubled (see Fixed), and when its section names `api_key_env`, `agent-cli providers` shows whether that variable is set (`set` / `NOT set`; a blank value counts as not set, in `doctor` too) instead of `local server`.

### Fixed

- **A `base_url` ending in `/v1` is no longer doubled for `llama.cpp`.** In v0.80.0 the kind sent to `/v1/v1/chat/completions`; it now sends to `/v1/chat/completions`. Addresses without a path (`http://127.0.0.1:8080`) still get the `/v1` they need.

Docs updated: doc/architecture.md, doc/config.md, doc/troubleshooting.md, doc/providers/strata.md, doc/providers/llamacpp.md, README.md, README_ja.md.

## [0.80.0]

### Added

- **A section of your own below `[provider]` names a provider of its own.** A section whose name is none of the eleven built-in kinds and which carries the key `api` is a **configured provider**: every setting stands in its section, and the provider is built and displayed — the startup banner, `agent-cli providers`, errors — under the name of the section.

  ```toml
  [provider]
  kind = "acme"          # or: agent-cli --provider acme

  [provider.acme]
  model       = "some-model"
  base_url    = "https://example.invalid/v1"
  api         = "openai"      # "openai" = Chat Completions, "anthropic" = Messages
  api_key_env = "ACME_API_KEY"  # optional on "openai", needed on "anthropic"
  ```

  - `model` and `base_url` are required, and `api` must be `"openai"` or `"anthropic"`: there are no built-in defaults for such a section. A missing key stops the start with an error naming the section and the key — `[provider.acme] missing key "model"` — and a wrong word names itself: `[provider.acme] api "grpc" is not "openai" or "anthropic"`.
  - The `"openai"` wire sends `Authorization: Bearer <key>` and is keyless without `api_key_env` (no header at all); the `"anthropic"` wire needs a key: without `api_key_env` the start fails with `[provider.acme] missing key "api_key_env"` — no key of another variable stands in — and a variable that is unset or blank fails the start with an error naming the variable — no request without a key goes out.
  - `--provider <name>`, `kind = "<name>"`, the `spawn` tool's `provider` argument, a persona's `model` / `temperature`, and `--model` all select and act on it. Besides the four keys above, only `temperature` and `request_timeout_secs` of the section have an effect; other keys are carried and ignored. Only the two HTTP wires exist — no Responses API, and no new wire for other protocols.
  - `agent-cli providers` lists such sections after the built-in kinds, with model and key status; `agent-cli doctor` counts the kind as known and reports a broken section with its error.
  - A section without the key `api` is kept and has no effect, as before, and selecting its name still fails with `unknown provider kind; a section [provider.<name>] below [provider] with the key "api" would name a provider of your own`.
  - The generated configuration and `example/config.example.toml` carry one commented, switched-off block showing the form, `[provider.example]`. The eleven built-in kinds are unchanged, and the key `api` keeps its meaning for `opencode`.

Docs updated: README.md, README_ja.md, doc/architecture.md, doc/config.md, doc/tools.md, doc/troubleshooting.md, doc/usage.md, example/config.example.toml.

## [0.79.1]

### Changed

- **An empty variable counts as not set for `codex`, `strata` and `maya`**, as it already did for `coralbricks`. If `api_key_env` names a variable that is empty or holds only spaces, the backend no longer starts and says `env var … not set`; `doctor` and `providers` show it as `NOT set`. Before, requests went out with an empty key. If your server needs no key, remove `api_key_env`; otherwise put the key into the variable.

### Fixed

- **`agent-cli doctor` follows `--provider` and `--model`.** It checked the configured backend and model whatever the options said.
- **The hint for used-up credit no longer speaks of a rate limit.** When the service answers `insufficient_credits`, as CoralBricks does with `HTTP 429`, the hint now says that the credit is used up and that waiting does not help.
- The link to the guide in the entry for 0.42.0 of this file works again.

Docs updated: doc/config.md, doc/troubleshooting.md, doc/usage.md, doc/providers/claude.md, doc/providers/codex.md, doc/providers/coralbricks.md, doc/providers/llamacpp.md, doc/providers/maya.md, doc/providers/ollama.md, doc/providers/strata.md.

## [0.79.0]

### Added

- **Two backends: `maya` and `coralbricks`.** Both speak the Chat Completions wire of `codex`, with streaming and tool use. `kind` alone is enough; `[provider.maya]` and `[provider.coralbricks]` override the defaults. With the real CoralBricks service a short answer was checked, a tool call was not. `maya` has not been tried with a running engine, only against a local stand-in.
  - **`maya` is [Project Maya](https://github.com/mw00/project-maya)**, a local engine that started from Strata. The defaults are `http://127.0.0.1:8080/v1` and the model name `maya`. No key is sent unless `api_key_env` is set. The port is that of Strata: to run both, give one of them another port and `base_url`.
  - **`coralbricks` is the hosted service of [CoralBricks](https://www.coralbricks.ai)**, by default with the model `coralbricks/glm-5.4-value`. Your prompts go to a third party and are billed.
  - `coralbricks` needs a key in `CORALBRICKS_API_KEY` and does not start without it; an empty variable counts as not set. The documents of the service call the variable `CORAL_API_KEY`; if you have that one, set `api_key_env = "CORAL_API_KEY"`.
  - Each reads only its own section, so no key of another backend is sent.
  - A `[provider.maya]` or `[provider.coralbricks]` section that is already in your configuration was ignored before and now takes effect when you select that kind.
- **`example/config.example.toml` and the comments of the generated configuration show both sections.** The selected backend stays `claude-cli`.

Docs updated: README.md, README_ja.md, doc/architecture.md, doc/config.md, doc/tools.md, doc/troubleshooting.md, doc/usage.md, doc/providers/coralbricks.md (new), doc/providers/maya.md (new), doc/providers/strata.md, example/config.example.toml.

## [0.78.0]

### Added

- **`agent-cli --setup-aiprj[=DIR]` sets up [aiprj](https://github.com/aquaxis/aiprj)** in the current directory or in `DIR`. It needs no configuration.
  - It downloads the installer of aiprj from its `main` branch and runs it, without a signature check. `AIPRJ_BRANCH` names another branch. `curl` and `tar` are needed.
  - The installer replaces `.agent-cli/config.toml` and `.claude/settings.json`. If one of them exists, agent-cli asks first; without a terminal it stops and changes nothing.
  - **The installed `.agent-cli/config.toml` turns on automatic approval of tool calls and the `spawn` tool in that directory.** A notice says so after the setup.
  - The installed file has no `[provider]`; it comes from your own configuration. If you have none yet, a notice says how to create it.
  - To remove aiprj, use its own installer. See "Setting up aiprj" in `doc/usage.md`.
- **`agent-cli setup` creates `~/.config/agent-cli/config.toml`** with the defaults if it does not exist. An existing file is never changed. It also works where agent-cli does not generate the file by itself: in a directory with a `.agent-cli/config.toml`, commands ended with ``missing field `provider` ``.

### Changed

- **The generated configuration selects `claude-cli` instead of `claude`.** This is the file that `agent-cli setup` or a first start without a configuration writes. Existing files are unchanged.
  - A first start now uses Claude Code. It needs the installed and logged-in `claude` program instead of `ANTHROPIC_API_KEY`.
  - **Claude Code's own tools run without the approval and the `[permissions]` of agent-cli.** Restrict them with the keys of `[provider.claude-cli]`; see `doc/providers/claude-cli.md`.
  - For the Anthropic API as before, set `kind = "claude"` or start with `--provider claude`.
- **`example/config.example.toml` selects `claude-cli` instead of `claude`.** If you copy it, agent-cli needs the installed Claude Code; for the Anthropic API set `kind = "claude"`.
  - The sections of `claude-cli`, `codex-cli`, `strata`, `ollama`, `opencode` and `llama.cpp` are switched on with their default values. To use one of them, change `kind`. Defaults that act differently once they are written stay switched off, with the reason beside them: `agent_tools`, `transport` and `approval_policy` of `codex-cli`, and `max_tokens` of `opencode`.
  - There is one `[provider.opencode]` section instead of two. It holds the values of `opencode-go`; those for a local `opencode serve` and for Zen stand in it switched off.
  - The model of `ollama` is the default, `glm-5.1:cloud`.

### Fixed

- **The quick start in the READMEs names the right command for creating the configuration**: `agent-cli setup`. `agent-cli config path` only prints the path.

Docs updated: README.md, README_ja.md, doc/architecture.md, doc/config.md, doc/troubleshooting.md, doc/usage.md, doc/providers/claude.md, doc/providers/claude-cli.md, doc/providers/opencode.md, example/config.example.toml.

## [0.77.0]

### Security

- **`[permissions]` rules let calls through that they should have stopped.** There were two flaws, both since the rules were added in 0.20.0:
  - **An allow rule for the commands of a directory allowed every command.** With `allow = ["bash(/home/alice/project/**)"]` and agent-cli running in that directory, `curl … | sh` ran without a question; `monitor` was the same. `bash(scripts/*)` also allowed `scripts/../../x`. Such rules now cover only programs whose path leads into that directory, such as `./run.sh`. **If you cannot update yet, remove such rules.**
  - **A deny rule with a pattern could be bypassed by writing the same call differently**, by accident as well. The call then went on as if no deny rule matched: to your approval, or without a question with `auto_approve_tools`, `serve` and `one-shot`. **If you cannot update yet, deny the whole tool**, as in `deny = ["read"]`: rules with a bare tool name were not affected. A call got through when the model
    - gave the arguments as a list instead of an object, whatever the pattern;
    - wrote a path differently: `read(.env*)` did not stop the absolute path of the same file, `src/../.env`, or a path with a variable;
    - started a program by another path: `bash(/home/alice/project/run.sh:*)` did not stop `./run.sh`;
    - searched a denied directory itself: `grep(priv/**)` did not stop `grep` in `priv`;
    - put extra spaces into a command, where the rule is a glob such as `bash(git push --force*)`;
    - wrote a host as `github.com.` or `git%68ub.com`; a rule with capital letters in the host never matched at all;
    - named an agent by its id where the rule has its name, or the reverse (`send_to`, `stop_agent`).

  The rules remain a guard against mistakes, not a sandbox. `doc/config.md` §12.6 says what they do not cover.

### Changed

- **Permission rules read an argument as the tool does, so some calls are decided differently.**
  - Deny rules cover more: other spellings of the same path, host or agent, and calls whose argument is missing or not a text. Arguments that are not a JSON object are refused before any rule.
  - Allow rules cover less: `read(src/**)` no longer allows `src/../.env`, a domain rule no longer covers an address that leads to another host, no allow rule with a pattern covers `file://`, not even `webfetch(domain:*)`, and no allow rule for a program path covers one with a variable or quotes in it, unless it is written the same way (write `bash(~/bin/*)`, not `bash($HOME/bin/*)`). Such calls now follow `default_mode`. If an unattended agent needs them, allow the path they lead to, or the bare `webfetch`.
  - Some rules that never matched now do, in `allow` as well: `webfetch` rules with capital letters or an IPv6 address, and rules with a colon such as `read(notes:2026/**)` or `bash(curl https://example.com/*)`. Check your allow list for them: `webfetch(*:*)` now allows every host.
  - An allow rule for an MCP tool no longer covers a tool of another server with a similar name: `mcp__me__cho` also covered `mcp__m__echo`. A rule without the `__` between server and tool, such as `mcp__m_echo`, gives a warning. It still works in `deny`, but no longer in `allow`.
- **`webfetch` no longer follows a redirect to another host.** The rules and your approval had only seen the first address. The model is told the new address and has to call again, so `example.com` to `www.example.com` takes two calls, and a list of allowed hosts needs both. Redirects on the same host work as before.
- **A `webfetch` rule that names more than a host gives a warning at startup**, for example `webfetch(https://github.com/**)`. It never matched. `webfetch(domain:github.com)` covers the whole host. Rules for a scheme, such as `webfetch(file:*)`, give a warning too.

### Fixed

- **A tool call whose arguments are not valid JSON is no longer run without arguments** with `claude`, `codex`, `strata`, `llama.cpp` and the cloud mode of `opencode`. The model gets an error as its result and can call again.
- **When the stream of an answer ends early, its tool calls no longer vanish without a word** with the same backends. None of them runs, and the prompt fails with a message that names them. If the answer was complete and only the end mark is missing, they run.
- **An error that the service reports in the middle of an answer is shown, and the prompt fails**, with `codex`, `strata`, `llama.cpp`, `ollama` and `opencode` with `api = "openai"`. It was ignored.
- **Answers are read whatever ends their lines**: streams with CRLF, from AI services and from MCP servers over HTTP, and a last line without a line break, also with `ollama`.
- **`agent-cli ask`, `/send --ask` and `send_to` with `delivery="ask"` say when an answer was cut off on the way** although the turn went on. `ask` prints a warning on stderr; stdout is unchanged. Both agents need this version.
- **`[history]` no longer uses a summary that was cut off or broke off**, also where the stream just ended. The oldest messages are dropped instead, as after any failed summary.
- **`SIGHUP` ends agent-cli as `SIGTERM` does**, for example when its terminal is closed. The running command, the processes of the backend and the MCP servers, the registry entry and the socket no longer stay behind. `one-shot` exits 129. Where `SIGHUP` is ignored, as under `nohup`, it stays ignored, and detached agents live on as before.
- **`one-shot` ends quietly when nobody reads its answer any more**, as in `agent-cli one-shot … | head -1`. It went on to the end of the answer and then crashed. It now stops its turn, cleans up and exits 141. If the answer cannot be written for another reason, such as a full disk, it says so and exits 1.
- **`list`, `providers` and other commands that print end quietly when nobody reads their output**, as in `agent-cli list | head -1`. They crashed. They now exit 141.
- **A tool call whose arguments are not an object no longer spoils the next request** with `codex`, `strata`, `llama.cpp` and the cloud mode of `opencode`.
- **A `one-shot` that a command of another agent-cli runs no longer leaves its registry entry behind** when both are ended by a signal.
- **`monitor` and `!` commands read output that is not UTF-8 to its end.** `monitor` stopped at the first such line, ended the command and reported success; a `!` command lost the rest of its output. The invalid bytes are now replaced, as with `bash`.
- **A line that is not UTF-8 from an MCP server, `claude` or `codex` no longer cuts the connection**, and a reply of an MCP server over HTTP no longer fails when a character is split between two network packets.
- **`read` and `grep` no longer crash on a huge `limit`, `-A` or `-C`.**

Docs updated: README.md, README_ja.md, doc/architecture.md, doc/config.md, doc/personas.md, doc/tools.md, doc/troubleshooting.md, doc/usage.md, doc/providers/claude.md, doc/providers/codex.md, doc/providers/llamacpp.md, doc/providers/ollama.md, doc/providers/opencode.md, doc/providers/strata.md, example/config.example.toml.

## [0.76.0]

### Changed

- **`claude`, and `opencode` with `api = "anthropic"`, may write up to 32000 output tokens in one answer instead of 1024** (4096 with Claude models before 3.7). Longer answers can cost more. The key `max_tokens` in `[provider.claude]` and `[provider.opencode]` sets the limit; `max_tokens = 1024` is the old one, but leaves Claude 3.7 to 4.5 no room for thinking. Raise it if answers are cut off.
- **An answer that was cut off counts as failed.** It was taken for a complete one. The interactive start shows what there is of it under `[failed]`; `one-shot` prints it, reports the error on stderr and exits 1. Complete tool calls in the answer still run, and the turn goes on. A call cut in half does not run.
- **`Esc`, a signal and the end of agent-cli now end a running `bash` or `monitor` command**, with everything it started. It used to go on. What it has changed stays. **Work that is to outlive agent-cli needs `run_in_background` of `monitor`.**
- **A missing file named with `--config` or `AGENT_CLI_CONFIG` is an error.** It was ignored as long as another configuration file existed, and its deny rules with it. If a script names a file that may be absent, leave the option out in that case.
- **`one-shot` reports failure in its exit status.** At the limit of `[runtime] max_tool_iterations` it prints an error and exits 1; it exited 0 without a message. It also exits 1 if its last answer was cut off or refused, or if it fails internally. On `SIGINT` and `SIGTERM` it cancels its turn, ends the processes of its backend and MCP servers, removes its registry entry and exits 130 or 143.
- **`one-shot --quiet` prints only errors, and warnings about an answer that was cut off, on stderr**, besides the answer on stdout. It had no effect.
- **`bash` and `monitor` commands are ended at their time limit, with everything they started.** A `bash` command went on running after it was reported as timed out, and so did what a `monitor` command had started. If a command is meant to go on, give it a larger `timeout_ms`, or start it with `run_in_background` of `monitor`. A background process whose shell has already ended is included if it still writes to the command's output; one with redirected output or a cleared environment runs on. Commands see the variable `AGENT_CLI_COMMAND`, by which agent-cli recognises their processes.
- **Permission rules that can never match give a warning at startup**, in `deny` and `allow` alike: rules for a tool agent-cli does not have, and rules with a `*` in the tool name, such as `*` or `mcp__*`. They never matched before either. Name each tool.
- **`example/config.example.toml` switches on `auto_approve_tools` and the `spawn` tool.** If you copy it, tools run without a question; only `[permissions] deny` rules stop them. The built-in defaults are unchanged. The file is shorter, marks every value that is not a default as a sample, and shows three keys it lacked: `request_timeout_secs`, `max_retries` and `app_server`.
- **The example personas have one structure.** `coder` may now use `edit`; `orchestrator` says what to do where `spawn` is not offered.
- The source files are divided by subject, and the unused code that moved a running turn to a sub-agent is removed. `/background` answers as before.

### Fixed

- **`claude` asks for thinking in the form the model takes.** Claude 4.6 and later decide themselves how much to think and send a summary; Claude 3.7 to 4.5 get a budget below the output limit. Until now every model got a budget as large as the limit, which the API does not allow. While a turn runs tools, the thinking is sent back with the calls, as the API requires.
- **`claude` leaves `temperature` out where the model refuses it**: with Claude 4.7 and later, and with Claude 3.7 to 4.6 while they are asked for thinking. A warning says so. This also applies to the `temperature` of a persona, and to `opencode` with `api = "anthropic"` for Claude 4.7 and later.
- **`thinking = false` switches thinking off** for the Claude models that think by default and allow it. A warning names a model that may think all the same.
- **Refused and withheld answers are reported as errors** with `claude`, `codex`, `strata`, `opencode` in cloud mode and `llama.cpp`. They could look like an empty answer.
- **A conversation shortened by `[history]` begins with a user message** for the Anthropic API.
- **A report from another agent reaches a working agent before its next request to the model**, not only after the turn. In interactive starts and with `claude-cli` and `codex-cli` nothing changes.
- **The model sees its own tool calls again.** `claude`, `codex`, `strata`, `ollama`, `llama.cpp` and `opencode` with `api = "anthropic"` sent the results of tools without the calls they belong to.
- **All tool calls of one answer run** with `codex`, `strata` and the cloud mode of `opencode`. Only the last one did.
- **Tools work with `llama.cpp`.** The calls of the model were ignored.
- **`/clear` also starts a new session with `persistent_session` of `opencode`.** After a single turn the old one went on. A new session now gets the whole conversation, also when the server has lost the old one.
- **`opencode-go` works with the generated configuration file.** It kept the address and the model of the local mode. If you want `opencode-go` with exactly `http://127.0.0.1:4096` or `claude-sonnet-4-5`, use `kind = "opencode"`.
- **`bash` and `webfetch` no longer crash when their output is cut inside a character**, for example in Japanese text.
- **A signal or `agent-cli stop` during the start ends agent-cli cleanly.** While MCP servers were being connected, a signal left the registry entry, the socket and the servers' processes behind.
- **The tool `stop_agent` says what became of the agent**: stopped, still finishing, or only sent `SIGTERM`. It always said "stopped".
- **`grep` names the file when it searches a single one.**
- **`monitor` no longer stalls** when a command writes more than 64 KB to stderr.
- **`agent-cli list` no longer removes the registry entry of a running `one-shot`.**
- **On a terminal without raw mode the spinner no longer overwrites the approval question.**
- **Tools are offered in the same order in every process**: that of `[tools] enabled`, then those of the MCP servers. The changing order could defeat a provider's prompt cache.
- **The last line of the conversation log is complete** when agent-cli ends.
- `agent-cli providers` shows the state of `opencode` and `opencode-go` instead of `no config`. The log no longer reports a renamed configuration key when none was renamed. `Tab` at an approval question no longer draws the normal prompt for a moment. The help of `one-shot` and `/permissions`, the comments of the generated configuration file and some error messages are corrected.
- **The documentation agrees with the program again**, among other things on the default models, `/reload-persona`, received messages and the interactive start.

Docs updated: README.md, README_ja.md, CONTRIBUTING.md, doc/architecture.md, doc/config.md, doc/personas.md, doc/tools.md, doc/troubleshooting.md, doc/usage.md, doc/providers/claude.md, doc/providers/codex.md, doc/providers/llamacpp.md, doc/providers/ollama.md, doc/providers/opencode.md, doc/providers/strata.md.

## [0.75.0]

### Added

- **Claude Code and Codex can call tools of agent-cli.** With `claude-cli` and `codex-cli` the model can now use `send_to`, `list_agents` and `stop_agent`, and so reach your other agents. This is on by default in the interactive start on a terminal. The new key `agent_tools` in `[provider.claude-cli]` and `[provider.codex-cli]` changes the list: tool names, `"mcp"` for all tools of the `[mcp]` servers, `"all"` for every tool, `[]` for none. It only narrows what `[tools] enabled`, the persona and `[mcp]` provide. **The way back** is `agent_tools = []`: the tools rest on an interface that Codex marks as experimental, and on one of Claude Code that is not fully documented.
  - **Piped input, `one-shot`, `serve` and detached agents offer nothing unless you write `agent_tools`**, and work as in 0.74.0. A piped script would otherwise lose its next line as the answer to a question, and `serve` and `one-shot` would run the calls without a question. A group of `serve` agents needs the key to reach each other through the model.
  - agent-cli runs these calls itself, under `[permissions]` and its approval, and shows and logs them like any other tool call. Interactively you are asked at the prompt. If you wrote the key, the next line is the answer with piped input, and `serve` and `one-shot` run what no deny rule stops. The time limit of the turn stands still while a question is open or the tool runs. The tools Claude Code and Codex have of their own stay outside agent-cli's approval, as before.
  - **These tools run outside Codex's sandbox.** If you name `bash`, `monitor`, `write`, `edit`, `webfetch`, `read`, `glob` or `grep`, a warning at startup says so. With `send_to` a read-only Codex can ask another agent with more rights to act. Interactively you are asked first; a `serve` agent sends without a question, but only if you wrote the key. A deny rule for `send_to` or `agent_tools = []` prevents it.
  - In the interactive start, too, nothing is offered by default with `mode = "gateway"` or `tools = []` of `claude-cli`. With `mode = "gateway"` and `agent_tools = ["all"]` the model uses only agent-cli's tools. The transports `items` and `oneshot` of `codex-cli` cannot offer any: a list written next to them is an error.
  - The MCP server name `agent-cli` is now reserved in the `--mcp-config` of `claude-cli`'s `extra_args` wherever tools of agent-cli may be offered. Where an administrator manages the MCP servers of Claude Code, it may refuse to start; the error then names `agent_tools = []`.

### Fixed

- **With piped input, a cancelled `claude-cli` turn no longer leaves the rest of its answer to the next one.** The cancelled turn now ends its Claude Code process, and the next turn starts a new one.
- **A new Claude Code process gets the whole conversation.** After a lost process or a changed system prompt it got only your earlier prompts, without the replies to them.
- **With piped input a turn that ended at once could leave agent-cli waiting for ever.** The next line was then never read.
- **Several messages of one turn are separated by a blank line** with `claude-cli` and `codex-cli`. They ran together.

## [0.74.0]

### Changed

- **`codex-cli` now talks to Codex through its app-server by default.** This is a changed default: agent-cli keeps one `codex app-server` running and exchanges JSON with it in both directions, instead of starting `codex exec` for every turn. The reply now arrives token by token. Codex marks its app-server as experimental. **The way back** is `transport = "items"` in `[provider.codex-cli]`; `app_server = false`, written out, means the same. If the app-server cannot be started, the turn ends with an error that names this setting; the transport never changes by itself.
  - Your settings are passed on: `model`, `sandbox`, `session`, `add_dir`, `approval_policy`, `bypass_sandbox_and_approvals`, and of `extra_args` the flags `-c`, `--enable`, `--disable` and `--strict-config`. For `skip_git_repo_check = false` and any other `extra_args` the app-server has no counterpart: they select `items`, with a warning at startup, or are an error if the app-server is written out.
  - The approval policy is `never` unless you set one. Whatever Codex asks for is refused and shown in the output, because nobody can answer it. `on-failure` is sent as `on-request`. If your Codex configuration uses `approvals_reviewer = "auto_review"`, set `approval_policy = "on-request"` to keep the reviewer at work.
  - A shell command that Codex is running may outlive a cancel or the end of agent-cli.
- **`claude-cli` exchanges JSON with Claude Code in every mode.** The prompt goes in as JSON on stdin, so with `oneshot`, `ephemeral` and `gateway`, too, it no longer appears in the process list and may be longer than a command line. `oneshot` still delivers the last result as a whole.
- **`oneshot` of `codex-cli` no longer puts the prompt on the command line or writes `.agent-cli-codex-cli-last.txt`.** It still delivers only the last message, once the run has succeeded. A leftover file can be deleted.

### Fixed

- **`mode = "gateway"` and `tools = []` of `claude-cli` now really run without tools.** Until now the MCP tools of your Claude account and Claude Code settings stayed available in these two cases. If you relied on them with `tools = []`, name the tools you need in `tools`, or the server with `--mcp-config` in `extra_args`. Nothing changes for other settings, for your own use of `claude`, or for agent-cli's own tools and MCP servers.
- **`/clear` also starts a new conversation in Claude Code and Codex.** Both went on with the conversation that had just been cleared.
- **A cancelled turn is stopped in Codex when the app-server is used.** Codex went on working and added the next prompt to the running turn.
- **A failed turn over the app-server no longer ends the next one.** A turn now ends only at its own end, an error that Codex retries does not fail it, and a request from Codex no longer holds it until the time limit.
- **A failed `claude-cli` turn shows the reason Claude Code gives.** When Claude Code no longer has the session to resume, the next turn starts a new one with the whole conversation.

## [0.73.0]

### Fixed

- **No sub-agent status row is left behind when the window is made narrower.** Lines that no longer fitted were folded by the terminal, and the redraw erased too few rows. The spinner now pauses for 0.3 s after a change of the window size, and a few blank rows can appear above the status rows. Known limit: when the window changes at the very moment the screen is redrawn, for example while you type, a stale row can still remain or one to three of the newest log lines can be erased. This is much rarer than before.
- **The input line no longer erases a line of the log.** This happened at the bottom of the screen when the typed text exactly filled the last column. The caret now also moves on to the next row at once.
- **Long Japanese input in a narrow window no longer leaves old rows on the screen.** A wide character that does not fit at the end of a row moves to the next one, which the row count did not take into account.
- **A block of rows that fills the whole window no longer copies itself into the scrollback of tmux.** Each redraw used to add another copy.
- **The spinner keeps its pace on the scrolled screen.** The wheel, keys and the mouse made it skip frames and turn faster.

## [0.72.0]

### Changed

- **The spinner on the sub-agents' status rows moves smoothly.** It now moves every 150 ms (at most about 200 ms) instead of about once a second: at the prompt, while you type, over an approval question and on the scrolled screen. Each redraw reaches the terminal in one piece, so the faster pace does not flicker.

## [0.71.0]

### Added

- **The interactive start runs two levels.** The main agent hands every typed prompt to a sub-agent over a private link and reports the answer; the sub-agents are reused, with at most [spawn] `max_children` running in parallel. Approval of a sub-agent's tool calls is asked at the main prompt; `Esc` cancels; `/clear` and `/reload-persona` wait for the prompts entered before them.

### Fixed

- **A provider error after a tool call left the history invalid (D-6).** The history kept the assistant message with the `tool_use` but no `tool_result` came after it, and nothing the following turns said satisfied the backends that reject that shape.
- **An agent could not start new agents after its binary file was replaced (A-13).** The restarted subprocess now serves again as before.
- **`/send` to a stopping peer reported "delivered" (E-10).** Delivery is now refused while the peer is stopping.

## [0.70.0]

### Added

- **Commands and prompts are accepted while a turn runs.** `Enter` used to do nothing until the turn ended. Now built-in `/` commands and `!` commands run at once, without stopping the turn. Prompts, custom commands and the built-ins that change the conversation (`/clear`, `/reset`, `/reload-persona`) are queued, confirmed with `[queued] …`, and run in the order they were submitted once the turn has ended. Cancelling the turn drops the queue and says how many lines went; `↑` brings each of them back.
- **A `!` command can run beside a turn.** The prompt stays usable meanwhile. Only one runs at a time: a second one is refused and stays on the line. The first `Esc` (or `/cancel`) stops the command, the next one the turn. If the turn ends first, queued lines wait for the command.
- **`/background` (or `/bg`) moves the running turn to a new sub-agent.** The sub-agent has the same provider, model, persona and configuration, gets the conversation with its tool calls and results, goes on with the work and reports the result back, while the prompt here is free. A running tool is finished first. **The sub-agent runs tools without asking**; `[permissions]` deny rules still apply. If it does not start or does not take the work, the turn goes on here. If it fails or is ended after it took the work and before it reports, this session is not told; see `doc/troubleshooting.md`.
  - Refused with the backends that run the work in a session of their own: `claude-cli`, `codex-cli`, and `opencode` against a local server. Also refused when no turn of yours is running, when another agent started the turn, while a move is already in progress, and when `send_to` is not available to the sub-agent.

### Fixed

- **The prompt is no longer released too early.** The end of a turn started by a peer, or the second end notice of a failed turn, could end the wait for a turn that was still to come or still running.
- **Answers and errors of very short turns are shown.** When a turn ended within about 100 ms of `Enter`, its answer or error never appeared on the screen.
- **`Esc` right after submitting a line stops that turn.** The cancellation was lost if the turn had not started yet.
- **A `!` command that prints without pause can be stopped.** `Esc` was lost while the command's output was backed up.
- **`/stop` no longer prints over the screen or blocks the keys.** It waits in the background and its result is printed when it arrives; `/spawn` and `/send` do the same.
- **`strata` uses the model and temperature it is given.** `--model` and the persona's `model` and `temperature` were ignored with this provider.

## [0.69.0]

### Fixed

- **The prompt row survives an out-of-band print at rest.** Any print made while the prompt sat idle — a sub-agent's notice, a `/send --ask` outcome, a `[clip]` line, the echo of a submitted line followed by a slash command or a blank line — ran the bare `clear_block(false)`/`reset()` pair, and the reset re-zeroed the renderer's bookkeeping, so the block climbed nothing: the freed rows were lost and the prompt jumped up by whatever the print did not refill (the `/send --ask` outcome gap, where the repaint was left to the idle beat and the prompt and band vanished for up to a beat). A surrendering print now goes through `PromptRenderer::surrender` — the same erase, plus the count of rows freed above the prompt row — and a repaint with no turn starting hands that hold net of the printed rows to `PromptRenderer::reset_holding`, which seeds it as the next render's shrink anchor: the prompt keeps its row and the unfilled rows become owned spare, while a print that fills everything lets the block grow downward as before. The freed count covers the owned blank rows, the peers' band and the rows above the prompt span, and the printed count is measured the way the raw print seam prints (per-line wrapping, CJK width, SGR stripped; a line the seam could not measure holds nothing rather than sinking the block). Bound by the replay pins over the whole envelope and by source-shape pins that hold every surrendering print site to the surrender/`reset_holding` pair.
- **`/send --ask` repaints the prompt and the peers' band at once.** The submit echo surrendered the whole tracked region, and the `SpawnedAsk` arm then stored the ask runner and painted nothing: the band the echo emptied stayed gone until the idle beat's next seventh tick (~1.05 s). The arm now repaints the prompt through the same hold as `Continue`.
- **Every pending `/send --ask` delivers its answer.** Ask outcomes were held in a single optional slot, so a second ask displaced the first, dropping its receiver with any answer still unsent. The slot is now a `PendingAsks` set polled by one select arm: outcomes print as they arrive, each labelled with the peer it came from (`[peer reply] {peer}: …`, `[send] {peer}: …`), and the set is cancel-safe — an outcome taken off a receiver by a poll that loses a `select!` race waits for the next poll instead of vanishing. Line mode's synchronous ask prints through the same seam and labels its outcome too.
- **`/send` is sent from this session, not from the peer it is addressed to.** Every delivery (`--prompt`, `--report`, `--ask`) built its message with the target's own id and no display name, so the receiving peer saw the message as sent by itself. The sender is now this session's id and display name; the resolved target only supplies the socket and the name in the confirmation. `peer` summaries also print through the raw seam like every REPL line.

## [0.68.0]

### Fixed

- **The `--exit-when-idle` help and docs match what each spawn path does.** The flag's `--help` text, `doc/usage.md` and `doc/config.md` claimed that `agent-cli spawn` launches its peers with `--exit-when-idle` by default and that `[spawn] exit_when_idle` applies to every spawn path. The behaviour is unchanged; the texts now state it. Command-line `agent-cli spawn` passes only its own arguments to the child, so the peer gets `--exit-when-idle` only when the flag is given and otherwise keeps waiting for prompts. The `spawn` tool follows `[spawn] exit_when_idle` (default `true`), and a call's own `exit_when_idle` argument overrides it per launch. The REPL's `/spawn` always sets the flag. The doc comments on `SpawnConfig` and `SpawnLimits` no longer mention a CLI flag overriding the config key.

## [0.67.0]

### Fixed

- **Spawned sub-agents leave on their own once their work is done.** Children launched in serve mode with `--exit-when-idle` — the `spawn` default — never exited, because the quiet check waited for a closed input channel that the serve loop never closes. A flagged child now begins its quiet exit as soon as its queue is empty after a processed input: it raises the session's `stopping` flag, so the IPC server refuses new prompts ("agent is stopping; message not accepted") instead of acking them, keeps serving for `QUIET_EXIT_SETTLE` (250 ms) anything it had already accepted, and then ends through the normal teardown. The serve teardown also re-polled the agent task's finished `JoinHandle`, so a quiet exit, a SIGTERM and `agent-cli stop` all panicked with "JoinHandle polled after completion" (exit 101); the handle is now awaited only once and each of these paths exits 0. Unit pins cover the queued and in-flight prompts served before the end, and an integration test (`an_exit_when_idle_peer_leaves_by_itself_after_its_work`) checks that a spawned peer leaves by itself and cleans up after its work.
- **Idle notices print above the sub-agent status rows.** An out-of-band line arriving while the parent sat idle — an `[info]` such as a peer report, or the `[peer reply]` / `[send]` outcome of `/send --ask` — was printed from the idle caret over the sub-agent status band, stranding stale band rows while the notice itself was overwritten by the next repaint. The display task now hands such a line to the input loop, which clears the prompt block, prints the line, and repaints the band and the prompt below it. Separately, the renderer's erase on the render path dropped its spare-row bookkeeping (`clear_block` zeroed `spare_rows` even with `keep_spare`), so every band shrink left an orphaned blank row; spare rows are now kept across renders and absorbed only by a surrendering clear. Regression pins bind the idle notice to the input loop and the spare row's survival from beat to beat.

## [0.66.0]

### Fixed

- **The idle sub-agent status rows repaint in place.** While the parent agent sat idle at the prompt, every at-rest beat (~1 s) appended a fresh copy of the live sub-agents' band below the old one instead of overwriting it, so the per-child status rows streamed away into the scrollback and a stale band stayed on screen after the children ended. The cause was the beat's `renderer.reset()` before the repaint: the band lives inside the prompt renderer's tracked region (`peer_rows` above the prompt, `cursor_row`, `spare_rows`, the hint), and the reset zeroed that bookkeeping, so `render`'s erase climbed nothing and each repaint stacked a new band under the previous one. The reset belongs only to the handoff arms, where output has just moved the cursor to a fresh line; at rest nothing has, so the beat now repaints without it. The rows are rewritten in place each beat — one row per child, constantly — and a shrinking or emptied band is anchored by `hint_anchor` with the prompt on its row, leaving no leftover rows when a child exits or the last one ends. A regression pin (`the_idle_band_beat_repaints_the_band_in_place`) binds the at-rest branch to its repaint with no reset before it.

## [0.65.0]

### Changed

- **The version carries to 0.65.0 above the v0.64.0 baseline.** No product change is bundled beyond v0.64.0 — the tree's latest product change remains the per-child sub-agent status rows shipped in v0.62.0 (v0.63.0, v0.64.0 and this release are pure carries) — so this release exists purely as the standing version-carry step (0.57.0 → … → 0.63.0 → 0.64.0 → 0.65.0) on the maintainer's direct order.

## [0.64.0]

### Changed

- **The version carries to 0.64.0 above the v0.63.0 baseline.** No product change is bundled beyond v0.63.0 — the tree's latest product change remains the per-child sub-agent status rows shipped in v0.62.0 (v0.63.0 was itself a pure carry) — so this release exists purely as the standing version-carry step (0.57.0 → … → 0.62.0 → 0.63.0 → 0.64.0) on the maintainer's direct order.

## [0.63.0]

### Changed

- **The version carries to 0.63.0 above the v0.62.0 baseline.** No product change is bundled beyond v0.62.0 — the per-child sub-agent status rows delivered there (commit `c05cecf` + `16d2f9d`) remain the tree's latest change, and the verification runs since (runs 026–027) found no defect — so this release exists purely as the standing version-carry step (0.57.0 → 0.58.0 → 0.59.0 → 0.60.0 → 0.61.0 → 0.62.0 → 0.63.0) on the maintainer's direct order.

## [0.62.0]

### Changed

- **Every live sub-agent's status is shown on its own terminal row.** The one-row composition shipped in 0.60.0 (`efb1f31`) joined all live children's faces with ` | ` into a single row; on the maintainer's direct order the band returns to one row PER sub-agent. `peer_status_rows` now maps each live child to its own row — oldest first (the spawn order), so the newest stands nearest the block end — and no join remains: each row carries only its own peer's face (`{spinner} peer {name} · {elapsed}[ · {turn}]`), flattened and cut with `truncate_display` to `width - 1` columns on its own, so a child's newline or control character can neither break its row nor touch a neighbour's, and a wide or crowded face overflows into nothing — the row truncates, the others stay untouched. The scrolled block's plumbing already counted a variable number of band rows, so the prompt renderer, the block plans and all paint sites compose the new rows unchanged. No children → no rows. The at-rest beat repaint, the spinner clock the rows ride and the band's display-only record are unchanged; the regression tests were re-pinned to the per-child semantics (spawn order, per-face flattening, per-row width budget, empty list, the exited child's row gone).

## [0.61.0]

### Changed

- **The version carries to 0.61.0 above the v0.60.0 baseline.** No product change is bundled beyond v0.60.0 — the sub-agent status row delivered there (`efb1f31`) remains the tree's latest change — so this release exists purely as the standing version-carry step (0.57.0 → 0.58.0 → 0.59.0 → 0.60.0 → 0.61.0) on the maintainer's direct order.

## [0.60.0]

### Fixed

- **All of an agent's live sub-agents compose into a single status row.** The idle sub-agent band previously painted one terminal row per live child, so a parent with several running sub-agents pushed the band up (or past) the block's height — and the one-row change is what the status display now assumes everywhere. `peer_status_rows` now joins every live child's face (`{spinner} peer {name} · {elapsed}[ · {turn}]`) with ` | ` into ONE terminal row — oldest first, newest nearest the block end — naming each peer, its operating time and its processing content. Names and turn text pass through `flatten_one_line` so no newline or control character can break the line, and the joined row is cut with `truncate_display` to `width - 1` columns (CJK-aware budget, the truncation keeping one column for itself). No children → no rows. The idle-band beat repaint, the spinner clock the rows ride and the band's display-only record are unchanged; tests were re-pinned to the one-row semantics (join order, flattening, width budget, empty list).

## [0.59.0]

### Fixed

- **A still-running sub-agent's status keeps updating after the agent's own turn completes.** The sub-agent status band under an idle prompt had no periodic recomposition: the zone beat paints only while a turn runs, the indicator's tick early-returns at rest, and every prompt render is event-driven — so after the parent's turn ended, a child still working kept its last painted row until the user typed something. The input loop's 150 ms reconcile tick now carries an at-rest branch (no overlay, no turn, no armed zone, prompt Ready) that composes the peers' band fresh every seventh tick (~1.05 s, matching the scrolled screen's own 1 s rest cadence) and repaints through the shipped handoff only when the composed face differs from the last painted one (`PromptRenderer.peer_face`): a tool change, a row lost on exit, or the elapsed face's advance reaches the screen with no user input. Off-beat ticks, unchanged faces and an empty-to-empty comparison cost nothing; the band stays display-only.

## [0.58.0]

### Added

- **Codex CLI can use its resident app-server JSON wire.** Set `app_server = true` (or `transport = "app-server"`) to run a resident `codex app-server --listen stdio://` child, resume Codex threads across turns, and stream text deltas as they arrive. Existing `codex exec` transports remain available. Exec-only settings that have no app-server protocol equivalent are rejected when this mode is selected.
  - Docs updated: `README.md`, `README_ja.md`, `doc/config.md`, `doc/providers/codex-cli.md`, `example/config.example.toml`, and the `DEFAULT_CONFIG` template in `src/config.rs`.

## [0.57.0]

### Fixed

- **The prompt submits when Enter arrives as the return glyph.** On macOS, Enter pressed with `fn` held (and caron-dead-key chords) keys down as the return-symbol glyph U+23CE, which crossterm carries as an ordinary `KeyCode::Char('\u{23CE}')` press — so the editor dispatch's `Char` arm typed `⏎` into the line instead of submitting, and the prompt was "not executed, just newline". A pure classifier (`is_prompt_enter_event`, beside `is_cancel_key`) now names both Enter shapes (the plain key and the glyph, any kind but Release, modifiers riding) and the three gates that previously hard-coded `KeyCode::Enter` route through it: the editor dispatch's Enter arm, the scrolled overlay's return-to-live gate, and the mid-turn `pending_edit_dispatch_key` barrier (so a turn keeps holding the buffer no matter which shape Enter takes). Every other key keeps the `Char` passthrough, so an unrecognized future shape degrades to a visible glyph in the buffer rather than a wedged loop; six new regression tests cover the classifier, the ready-prompt submit and the mid-turn gate.

## [0.56.0]

### Changed

- **The startup logo no longer overflows a narrow terminal.** The REPL header's ASCII-art `AGENT CLI` block is now measured against the terminal's width before it prints (`PromptRenderer::terminal_width()`, each row in display columns): if any row would exceed the width — today the widest row is the version-tail line at 61 columns — the whole logo is withheld, so a narrow terminal sees neither wrapped nor truncated block letters. The boundary is derived from the composer's actual rows, so a longer version string widens it automatically; wide terminals, wide pipe targets and the non-TTY 80-column fallback print the banner exactly as before, and the header's `id`/`name`/`provider` rows below the logo are unaffected.

## [0.55.0]

### Added

- **Refactoring: the interactive session's largest module is split further.** The 7,831-line `src/app/mod.rs` now shares its content with three cohesive siblings: `app/prompt.rs` (the `PromptRenderer` and its layout/anchor helpers), `app/line_loop.rs` (the piped-input loop) and `app/runners.rs` (`run_headless` / `run_oneshot`, named to avoid shadowing `tokio::sync::oneshot`); `mod.rs` shrinks by roughly a thousand lines with `PromptState` staying beside its two input loops. Parameter lists became small structs (`RenderParams`, `PromptRunParams`), removing the last two `#[allow(clippy::too_many_arguments)]`, and the y/N acceptance rule the raw and piped paths share now lives in one pure, unit-tested helper (`is_approval_affirmative`). The selftest's two subprocess harnesses share one staging helper (`stage_subprocess`) so their spawn/registration steps cannot drift apart. No behavior change: 697 tests pass.

### Fixed

- **The docs no longer describe the mouse and typing behavior that was withdrawn in 0.54.0.** `doc/usage.md` said the reasoning-click toggle works "at idle only" and that a running REPL "discards every key except Esc/Ctrl+C", and both READMEs said the wheel/drag "stand down" while an agent runs — none of that matches the shipped behavior, where wheel, drag-select, click-toggle and the editable prompt all keep working mid-turn (Enter stays held). The `!`-shell example also cited the removed `src/app.rs` path. A new "prompt available during a turn" bullet states what typing mid-turn actually does now.

## [0.54.0]

### Fixed

- **The text typed while an agent runs stays on the line.** The mid-turn prompt (added in v0.53.x's instruction cycle) let Enter reach the same shared editor dispatch the at-rest flow uses, and its Enter arm consumed the buffer (`submit()` takes the line) before the mid-turn refusing arm dropped it — so pressing Enter mid-turn wiped the characters being typed, from the buffer and the screen alike. Enter (like Tab) is now dropped before the dispatch by a pure gate, so the buffer and caret stand exactly as they stood and the line survives to the prompt's return; the tool-approval takeover stows the typed buffer instead of replacing it, so the mid-turn text also survives an approval's y/N interruption.

### Added

- **The sub-agent status rows animate their spinner in phase with the run.** The `peer <name> · <elapsed>` rows now lead with the Terminal Spinner: in phase with the running turn's frame while a turn runs, on a display-only one-beat-per-tick clock when the prompt is idle. A spawned peer's status row animates even when this session sits at rest.

### Changed

- **The prompt stays interactive while an agent runs.** The prompt line (with the editing buffer and its caret) stays visible and editable during a turn — the running display (spinner, peers' band) composes above it — and the log's mouse operations keep working mid-turn: the wheel scrolls and a drag selects and copies exactly as they do at rest, while the turn keeps streaming into the record beneath (the pinned status row's elapsed time keeps counting live under a scrolled view). Submitting with Enter remains barred until the turn ends; the mid-turn text is never wiped.

## [0.53.5]

### Fixed

- **A long session's history no longer outgrows the provider's context window.** Each compaction spliced its summary in as a `System` message, and the next compaction counted every leading `System` message as the protected persona prefix — so no summary could ever be folded or dropped again. A session that compacted on every turn (an ATHENA Core Agent relayed hundreds of prompts over hours) piled up one summary per compaction until the request exceeded the model's window and every turn failed with "prompt too long". Only the persona prefix is protected now; earlier summaries (`[Summary of …]`) are history, eligible to be summarized again or dropped.

## [0.53.4]

### Fixed

- **A character split across network chunks is no longer turned into U+FFFD.** The ollama NDJSON stream and the shared SSE stream decoded each chunk on its own, so a multi-byte character (every CJK character is three bytes) that straddled a chunk boundary became two replacement characters — in the model's text and in the files an agent wrote from it. The decoder now holds an incomplete trailing sequence until the next chunk completes it (`Utf8Carry`); only bytes that can never form a character are replaced.

## [0.53.3]

### Fixed

- **A peer's turn that starts with history compaction still sends its reply.** The reply to an `ask` (or any prompt with a reply socket) was cut from the history at the index the prompt had before the turn; with `[history] enabled = true`, compaction at the turn's start removes older messages, so that index could lie past the end of the shrunk history. The slice then panicked, the agent loop ended without a word — the reply never left, and every later prompt was acknowledged and never processed, while the process and its socket stayed up. The reply is now taken from the messages that follow the turn's own prompt, found after compaction.

## [0.53.2]

### Fixed

- **A permission rule scoped to `stop_agent` now matches.** `stop_agent(<pattern>)` looked for a `peer` argument the tool does not have, so a scoped rule such as `deny = ["stop_agent(worker-*)"]` never applied; the rule's subject is now the tool's `agent` argument, as `doc/config.md` documents.

### Changed

- **The source is reorganised without changing behaviour.** The 9,900-line `src/app.rs` is now `src/app/` with the slash-command glue, the turn indicator, the turn zone and the scroll overlay in their own submodules; the HTTP back-ends share one SSE stream loop, one error-response check and one OpenAI chat frame parser, and the Claude Code / Codex CLI back-ends share their binary lookup and prompt assembly; long parameter lists became small structs; and comments no longer cite internal planning ids, so each explains itself.
- **The docs match the code again.** `[spawn] exit_when_idle`, the `--exit-when-idle` flag and the spawn tool's `exit_when_idle` argument are documented; the websearch `provider` row lists only `tavily`, the one value the tool accepts; the example config's `persona_file` and `registry_dir` comments describe the real defaults; the architecture map lists `codex_code.rs`, the IPC `Context` message and the new `src/app/` layout; and both READMEs list `/permissions` (the Japanese one also `one-shot`).

## [0.53.1]

### Fixed

- **The first wheel notch moves the log by the same three rows as every other notch.** Leaving the live view adds the `Message below` marker row to the pinned block, and the scrolled body used to shrink by that row from the top, so the first notch moved the log by only two rows and hid the three newest rows instead of one notch's worth; every later notch moved by three. The scrolled body is now sliced so the marker covers the body's last row (`slice_offset`), keeping every row exactly one notch away from where the live screen had it, and the wheel's clamp reads the live screen's body, so the first notch clamps like the rest and the furthest notch still shows the log's first line at the top. The drag-to-copy slice follows the same arithmetic, so the highlight and the clipboard still agree.

## [0.53.0]

### Added

- **The `[tool-call]`/`[tool-result]` traffic can be silenced with `[ui] show_tool_results = false`.** The new key (default `true`) gates the two `display_event` arms so the tool call and its result print nothing while a turn runs — a turn reduces to its `[answer]` text and the completion mark — whatever the progress indicator is doing; the model and the conversation log still receive every call and result in full, and the progress indicator keeps drawing.

## [0.52.0]

### Fixed

- **The 1.99 clippy generation's two standing notices are cleared.** The
  children-of indicator sorted its rows with a closure comparator
  (`unnecessary_sort_by` at `src/app.rs:2412`) and the doctor's clipboard
  report built a constant line through `format!` with no interpolation
  (`useless_format` at `src/commands.rs:1250`); the former now sorts through
  `sort_by_key` on `started_at` (identical order, the oldest-first face the
  row-stacking rule pins) and the latter constructs the line directly with
  `String::from`. Verified: build clean, 669 unit + 6 integration tests green,
  clippy finishes with zero warnings.

## [0.51.2]

### Fixed

- **The prompt-line doc comment sits above `prompt_line_role` again.** The
  comment ("The prompt's colour for a line that is being typed or echoed …")
  has drifted below its function during earlier restructuring of the display
  loop and stranded itself just above `run_oneshot`, where the 1.94.1 clippy
  generation reported `empty_line_after_doc_comments`. The comment is
  reattached above its function.
- **The indicator's tool rows render through shared pure helpers.** The
  `ToolCall` / `ToolResult` arms of `display_event` now consult
  `state.compact_output` via the new `tool_call_line()` / `tool_result_line()`
  helpers (which wrap `one_line_tool_call` / `compact_tool_result`), and the
  two drawing tests — which only built a `DisplayState` nobody read and were
  flagged as unused assignments by the newer clippy generations — pin the
  helpers directly instead.

## [0.51.1]

### Fixed

- **The release workflow's section-title extraction stands the CHANGELOG's
  current layout.** The title summarizer only stripped a `### Fixed` heading,
  so sections that open with another kind (`### Added`, `### Changed`,
  `### Removed`) shipped titles carrying the heading and bullet markup
  verbatim (`v0.51.0 — ### Added - **The agent-cli --help output opens with
  a usage link`). The extraction is a function now and handles every
  layout, and the publish run repairs the affected older releases' titles
  as well.

## [0.51.0]

### Added

- **The `agent-cli --help` output opens with a usage link** — `Usage reference:
  https://github.com/aquaxis/agent-cli/blob/main/doc/usage.md` renders as the
  first line of the top-level help (both `-h` and `--help`), pointing at the
  GitHub page of `doc/usage.md`. The URL is built from the crate's
  `CARGO_PKG_REPOSITORY` (Cargo.toml's `repository` field), so a fork's help
  points at the fork's own usage page. A regression test pins the link to the
  help's first line and its placement ahead of the usage line.

## [0.50.0]

### Added

- **An `orchestrator` example persona ships under `example/agents/`** — a
  fourth bundled persona that formalizes the spawn/send_to delegation loop
  the multi-agent guide describes: the body instructs the agent not to
  implement anything itself but to observe the working tree and to
  decompose, delegate (one instruction per message, fire-and-forget
  `spawn` with `prompt`, plus `send_to` with `delivery="ask"` to collect),
  wait, and iterate until the delegated tasks land, with explicit prohibitions
  against blind resend loops, ledger rewriting, and out-of-scope work.
  It is verified to parse by `bundled_example_personas_parse` like the
  other three, and `doc/personas.md` §7.4/§8.2 document it.

### Fixed

- **The bundled `coder` and `reviewer` example personas now name the
  canonical tool names.** `allowed_tools`/`denied_tools` in
  `example/agents/coder.md` and `example/agents/reviewer.md` carried the
  retired names `shell`/`fs_read`/`fs_write`; the tool registry resolves
  them via the legacy alias map (`src/tools/mod.rs`), so the effective
  permission sets were correct — no functional harm (verified by the
  registry tests) — but the files presented names that the `/tools` output
  and the docs use differently, and the coder's body text invited the model
  to call tools the registry never registers by that name. Both files and
  `doc/personas.md` §7 now read `bash`/`read`/`write`, and the `.gitignore`
  entry that still named the retired `codex-code` oneshot file follows the
  renamed backend kind.

## [0.49.0]

### Changed

- **While a turn is running, mouse operations are prohibited.** The three
  mouse behaviors the REPL performs — the wheel scrollback, the
  progress-indicator click (the thinking view's toggle) and the drag
  select-and-copy — are now barred while an agent turn is in flight: a
  mouse event mid-turn performs nothing (no view move, no toggle, no
  selection and no copy report), so the running turn's own output surface
  stays the turn's alone. At rest the mouse behaves exactly as shipped:
  the wheel scrolls the session log behind the pinned prompt, a drag
  selects and copies on release, and the terminal's own selection keeps
  its Shift override.

- **The `claude-code` and `codex-code` backend kinds are renamed
  `claude-cli` and `codex-cli`.** The configuration surface (`kind =`
  values, the `[provider.claude-code]` / `[provider.codex-code]` table
  keys, the `--provider` accepted values and its help row), the provider
  diagnostics and error prefixes, and every doc row that named the old
  kinds now use the new names. Files `config.toml` written with the old
  kinds must be updated: `kind = "claude-code"` becomes
  `kind = "claude-cli"` (and its table `[provider.claude-code]` becomes
  `[provider.claude-cli]`); the same shape applies to
  `codex-code` → `codex-cli`. The child binaries the backends spawn (the
  `claude` and `codex` executables) and the backends' wire behavior are
  unchanged.

## [0.48.0]

### Fixed

- **After the `[answer]` display finishes, the prompt is displayed again — every
  time.** A turn's terminal event now always hands the bottom rows back through
  the shipped flow (the pending wait or, for a turn the REPL did not submit, the
  same hand-off the typed path returns through), so the prompt never has to wait
  for a mouse click or a later keystroke. Two shipped display deferrals are
  repaired with it: the running-turn marker no longer drops a still-streaming
  turn (its edge only ends at the terminal event now), so the remaining deltas
  of an answer stay composed above the running display instead of painting over
  the freshly returned prompt, and the turn's row erase writes each named row's
  first column again (the shipped emit had the row and column in the other slot,
  so every pass swept the banner row's columns and never the rows it named).

## [0.47.0]

### Fixed

- **A mouse click no longer shifts the display by one row, and no longer
  re-draws the prompt.** Clicking the session log (a plain press-and-release
  on a log row) used to end the mouse pass by repainting the pinned prompt
  block from scratch — the same tail path a wheel notch or a drag takes.
  A click that changes nothing now changes nothing on screen: the press
  records the drag's anchor without painting, the release repaints only
  when the gesture actually put the scrolled screen up (a real drag, or a
  wheel notch), and an empty gesture no longer spawns the clipboard copy
  command. Wheel scrolling, drag-select-and-copy (`[clip]` report included)
  and the thinking view's click-toggle are unchanged.

## [0.46.0]

### Added

- **`agent-cli one-shot <prompt>` — run one prompt and exit.** A new subcommand
  takes one prompt, runs it to completion through the configured backend (with
  tools, MCP servers, and the persona's model/temperature applied), prints the
  answer as it arrives, and exits — no REPL, no IPC server, no registry entry.
  Takes the same `--provider` / `--model` / `--persona` / `--name` / `--group` /
  `--auto-approve-tools` startup options as `run`; `--quiet` prints only the
  answer text, nothing else.

## [0.45.0]

### Changed

- **While the agent runs, the spinner-and-elapsed clock is the terminal's
  bottom-most line.** The screen's bottom line now shows the running clock
  (`⠋ 12.4s`) for as long as the turn runs, with the reasoning block above it
  and the subagent rows above that; the prompt line re-appears on the bottom
  the moment you can type again — when the turn ends, when you stop it
  (`Esc`), and at the tool-approval prompt. A half-typed line is kept: it is
  re-displayed with the prompt at the handoff. Key meanings are unchanged
  (`Esc`/`Ctrl+C` still stop a running turn), and while you are scrolled back
  the pinned block keeps its composition (the clock row above the prompt
  line, `Message below` above that).

## [0.44.0]

### Removed

- **Prompts typed while a turn runs are no longer queued — the REPL ignores
  them until the turn ends, as it did before v0.38.0.** With the queueing
  feature removed, the prompt stays reserved for the running turn:
  only `Esc` (or `Ctrl+C`) acts while the agent is streaming a response or
  running a tool — it stops the turn and hands the prompt straight back —
  and every other keypress is ignored. The `[queued: N]` notice is gone,
  and the prompt returns to you as soon as the current turn finishes.
  To send a second message while a turn runs, stop the turn first
  (`Esc`), then submit everything you need. Shell (`!`) and slash-command
  (`/`) lines keep running only at the idle prompt, unchanged, and the
  queued-delivery drain of a shutdown (`stop queued` …) is a separate
  mechanism and keep its behaviour.

## [0.43.0]

### Changed

- **The example configuration's sample models stand at the newest ids, each
  evidenced live.** `example/config.example.toml` — the commented template
  pointing at [`doc/config.md`](doc/config.md) — refreshed its `model`
  lines: claude `claude-opus-5-5` and opencode `claude-sonnet-5-5` (the
  Anthropic lineup the docs name), claude-code `opus` (the alias the
  running `~/.claude/settings.json` itself carries), codex and codex-code
  `gpt-5.6-terra` (the Codex CLI's own live default, `codex exec` verified),
  ollama `glm-5.3-flash:cloud` (the server's own newest-GLM pointer),
  opencode-go `minimax-m3.1-flash` (the newest open-weights id with tools on
  the `/zen/go/v1` catalogue). Shipped defaults in
  `[provider.codex-code]` samples elsewhere are untouched — they record
  the code's own defaults, not the example's pointers.
- The `--provider`/spawn provider kind lists in `doc/usage.md` and
  `doc/tools.md` name `codex-code` beside the other eight kinds.

## [0.42.0]

### Added

- **A new backend, `codex-code`: the locally installed OpenAI Codex CLI driven
  the way `claude-code` drives `claude`.** `provider.kind = "codex-code"`
  spawns `codex exec` per turn and maps its `--json` event stream onto the
  usual provider events, so the REPL, personas, peer IPC, conversation
  logging and custom slash commands wrap around Codex with no API key — the
  CLI's own authentication (ChatGPT login) is inherited. Sessions persist
  codex-side: the first turn's `thread.started` thread id feeds
  `codex exec resume <thread_id>` from the second turn on, and the
  transcript is never re-sent (only new user turns ride the prompt, which
  arrives on stdin). Delegation only: Codex runs its own tools inside its
  own sandbox and reports them executed (`command_execution` items are
  never converted to agent-cli tool calls, which would run them twice) —
  agent-cli's tool registry and approval prompt are not involved, and
  Codex offers no gateway-mode counterpart of `--tools ""`. Configured
  over `[provider.codex-code]`: `bin`, `model` (`-m`), `transport`
  (`items` — the turn-grain `--json` stream, texts whole per completed
  item, no token deltas on the probed CLI — or `oneshot`, the whole reply
  read back from `--output-last-message`), `session` (`persistent`, the
  default, or `ephemeral` via `--ephemeral`), `sandbox` (`-s`; the backend
  default `workspace-write` because Codex's own default is read-only and
  would block every delegated tool), `add_dir` (`--add-dir`),
  `approval_policy` (`-c approval_policy=…`),
  `bypass_sandbox_and_approvals`
  (`--dangerously-bypass-approvals-and-sandbox`), `skip_git_repo_check`
  (default `true` — outside a trusted git directory codex refuses to run
  without it) and `turn_timeout_secs` over the claude-code defaults. A
  lost thread (the CLI's "no rollout found for thread id" signature)
  clears the recorded id and the next turn re-enters fresh; a timed-out
  child is killed likewise. New guide
  [`doc/providers/codex-code.md`](doc/providers/codex-cli.md).
- `agent-cli providers` reports the resolved `codex` binary for the
  codex-code backend, and `agent-cli doctor` checks it plus `--version`
  when `provider.kind = "codex-code"`.

## [0.41.0]


### Changed

- **The source is one shape where it used to be many, and carries no dead
  weight.** The five providers assembled the same HTTP error chain by hand —
  the request id read from the headers or the body, the status and reason,
  the body, the hint, the provider context — so one call,
  `http_error(provider, status, headers, text, context)`, now builds it and
  the five sites pass what each already had (`claude`, `codex` with its own
  kind label, `llamacpp`, `ollama`, `opencode`). The same consolidation
  collapses the eight verbatim test contexts into one `test_ctx()`, and
  resolves the eleven `#[allow(dead_code)]` blankets item by item: six stood
  over something nothing calls and the item goes with the blanket
  (`bytes_to_lines` and the imports only it used, `AppError::Tool`/`Ui`/
  `Agent` and their constructors, `RegistryHandle.dir`, `ConversationLog.path`,
  `Agent.name` with its two construction sites), four stood over something
  that is called so only the blanket goes (`Agent.config`,
  `RegistryHandle.socket_path`, `LogEvent`, `ToolRegistry::names`), and the
  test-only `GroupId::generate` keeps the item behind `#[cfg(test)]`. clippy
  now reports **0 warnings**; the seven it used to report are fixed at their
  sites (`is_none_or`, `&Path` for `&PathBuf`, the merged `if let`) rather
  than tolerated. No behaviour changed and no test was removed.

### Fixed

- **The elapsed row no longer lands on the prompt's bottom line.** The
  running display painted relative to the caret, which during a turn stands
  inside the prompt block, so a turn the input loop had not submitted itself
  — a peer prompt arriving over IPC, a queued prompt the agent dequeued, the
  window right after a drain — could repaint the spinner and the elapsed time
  onto the bottom-most row about ten times a second. The prompt block now
  owns its rows: `StatusIndicator` carries a `prompt_owned` flag that stands
  down every cursor-relative write (the tick, the paint, the repaint, the
  clear, and the finish's screen write — the transcript record still runs, so
  the outcome line is never lost), and a 150 ms reconcile step hands the rows
  above the prompt to the turn zone the moment a turn is seen in flight that
  the loop did not submit, handing them back when it ends. The beat's paint
  loops are also floored at the prompt's top edge, so a clock block or a peer
  band taller than the space above the prompt drops only its lowest reasoning
  rows and keeps the elapsed row. The bottom-most line is the prompt's alone,
  and the elapsed row stays displayed above it.

## [0.40.0]

### Added

- **The terminal composes four display regions while a turn runs.** From
  the top: the agent's log (scrollable, mouse-selection-copyable), the
  run's spinner-and-elapsed block, the running subagents' rows (each
  carrying its operating time and its processing content — e.g.
  「peer alpha · 1m05s · tool bash」, degrading to the shipped
  「peer <name> · <elapsed>」 when the state is unavailable), and the
  bottom-most line kept for the prompt, with the half-typed line
  untouched by every redraw. The live screen's composition is carried by
  a transcript-backed turn zone: while the turn runs the zone is the sole
  writer on the rows above the pinned prompt span, a 100 ms beat
  repainting the clock block, the peer band and the log's tail from the
  transcript record (the sweep never enters the typed line); at the
  turn's end the zone hands the screen back to the shipped renderer with
  the outcome line in the log. The scrolled screen keeps its shipped
  pinned composition. The subagents' processing content is transported
  through a new `turn` field on the agent registry (old registry files
  load unchanged). A bare `Enter` — Enter with an empty input line — is
  now ignored on the raw editor's path instead of submitting; whitespace-
  only input still submits.

## [0.38.0]

### Added

- **Prompts typed while a turn runs are queued, and run in order once the
  turn finishes.** The REPL used to ignore every keypress except Esc and
  Ctrl-C while the agent was thinking or calling a tool — a second prompt
  typed during the work was silently lost. The input loop now keeps its
  line editor open during the turn (`PromptState::Pending`): every key is
  fed to the same `InputState` the idle prompt uses (including Tab's slash
  completion), and Enter enqueues the line onto the agent's existing FIFO
  input channel as a `UserPrompt` while the turn keeps running — the agent
  picks the queued prompt up and runs it right after the current turn ends,
  with no preemption of the running work and no parallel execution. The
  queue's only face is a one-line `[queued: N]` notice printed under the
  prompt when the count changes: the queued prompts are readable as a
  count and uneditable, and nothing of the running turn's display is
  taken. The prompt stays occupied until the drain is finished — it only
  returns to `Ready` when nothing is queued and no turn is in flight (the
  release gate closes the dequeue race where the next queued turn has
  already started by the time the previous terminal event arrives), with a
  short self-healing tick as the fallback for stale idle notifications.
  Shell (`!`) and slash-command (`/`) lines are refused mid-turn with an
  inline notice and stay editable — they still run at the idle prompt
  only. The half-typed draft is snapshotted before a tool-approval prompt
  pops the editor and restored verbatim after it resolves, so queuing
  never destroys work in progress, and the cancel keys keep their shipped
  meaning: Esc during a turn cancels that turn only — every queued prompt
  stays queued and runs after it. The piped/line-mode loop (tests) accepts
  lines during a turn on the same terms.

## [0.37.0]

### Fixed

- **History compaction counts the real payload, and can truncate the kept
  window's oversized tool results.** A live session could still die with
  `prompt too long; exceeded max context length` even with `[history]`
  enabled, for two structural reasons, both fixed: the token estimate
  counted only each message's content bytes ÷ 4 — an assistant's
  `tool_calls` argument JSON and its echoed-back `reasoning_content` were
  invisible, and CJK text (one token per 1–1.5 characters, not per 4) was
  undercounted by multiples, so a Japanese session blew past the configured
  budget before the estimate said anything; and the compact pass could
  summarize and drop only the *old* span, leaving the kept window
  (`keep_recent_turns`) verbatim — one enormous `ToolResult` in it, a full
  debug log a single tool call returned, was unremovable and alone exceeded
  the provider's context window. The estimate now weighs CJK codepoints
  three-to-one, adds the tool-call argument/name/id and the reasoning
  content, and adds a 16-unit per-message envelope (err over, never under);
  when the history is still over budget after summarizing and dropping, the
  kept window's oversized `ToolResult` contents are truncated to at most
  half the configured token budget, head kept, with an explicit
  `… [truncated N characters by history compaction]` marker. Within-budget
  results and the old span are never touched, and a disabled `[history]`
  behaves exactly as before.

## [0.36.0]

### Added

- **`[spawn] exit_when_idle`: the auto-exit is configurable, and on by
  default.** The `[spawn]` configuration section gains the switch (default
  `true`): peers launched by this configuration spawn themselves out of
  existence once their work is done — the spawn tool's and the REPL's
  `/spawn` children leave when the queue is quiet, instead of standing by
  forever. Set `exit_when_idle = false` to restore the parked behaviour;
  the `spawn` tool call also accepts an optional `exit_when_idle` argument
  that overrides the configuration for that one launch. The interactive
  REPL's own session never auto-exits, `stop` still works before the quiet
  point, and the shipped teardown (`stopping` gate, drain, registry and
  socket cleanup) is the exit path.

## [0.35.0]

### Added

- **`--exit-when-idle`: spawned agents end their own session when the work
  is done.** A peer launched by the `spawn` tool (or `/spawn`, or
  `agent-cli spawn`) now runs with the flag set: after it finishes the last
  input queued for it — the channel is empty and closed — its agent loop
  ends and the serve process takes the shipped teardown (the `stopping`
  gate's truthful replies, the drain within `SHUTDOWN_DRAIN_TIMEOUT`, the
  registry entry and socket removed), instead of parking on the shutdown
  watch forever. The parent needs no `stop` choreography: a fire-and-forget
  spawn does its work and leaves. The interactive REPL is untouched
  (`exit_when_idle` is forced `false` there), a `stop` on a peer still
  works before the quiet point, and the shipped exit seams are unchanged.

## [0.34.0]

### Fixed

- **Clicking the progress block no longer surfaces the elapsed display on
  the wrong row.** Clicking right after scrolling back while a turn runs
  used to expand the reasoning view one row displaced from the clicked
  place: the hit test raced the indicator's own in-place repaints through
  the physical-cursor query. The block's first row — the spinner-and-
  elapsed row itself — is now excluded from the click rule (toggling the
  thinking view is for the reasoning rows alone), a one-row block is
  never a hit, and a query error clicks nothing instead of taking a
  stale answer at face value.

### Changed

- **A cancelled turn announces itself as `[info] cancelled by user`**
  instead of the bare `[cancelled]`: the three cancel paths — stopping a
  `!` command, cancelling a running turn with `Esc`, denying a pending
  tool at the approval prompt — print the same `[info]`-prefixed, dim
  grey line that other informational events carry, and each resumes the
  prompt exactly as before. The `Role::Cancelled` palette entry retires
  with the change (`agent-cli` keeps no role without a call site).

## [0.33.0]

### Changed

- **The scroll marker reads `Message below` in inverted text and
  background.** While you are scrolled back from the log's bottom, the
  screen's bottom line — the pinned clock's row while a turn runs, a
  one-row block beneath the pinned prompt line at an idle prompt — shows
  `Message below` styled in reverse video (the mouse-selection's shipped
  mechanism) instead of the spinner-and-elapsed display, which is
  withheld while the view is off the bottom and returns with it. The
  marker replaces the interim `▼スクロール中` face.

### Fixed

- The scrolled-marker test that asserted an impossible narrow-width
  cut (`▼スクロ...` at width 8): the shipped truncation yields
  `Messag…`, and the assertion now says so.

## [0.32.0]

### Added

- **Subagent status rows, stacked above the bottom block.** While your
  spawned subagents run, the REPL shows one row per live child — its name
  and operating time (`peer <name> · <elapsed>`), stacked directly above
  the bottom block on both screens, the newest nearest the block. A row
  that a child's reap retires vanishes at the next beat; the rows are
  transient state and are never recorded into the transcript. The
  spawned-at-order is the registry's read, sorted oldest-first, so the
  stack reads bottom-up (the newest just above the block).

### Fixed

- **The clock keeps the screen's bottom row when subagents show.** The
  subagent rows used to paint beneath the pinned clock on the scrolled
  screen, and the live screen had none at all; the pinned zone is now
  laid out by one pure arithmetic (`subagent_row_plan`) that fills the
  zone top-down with the peer rows and gives the bottom block the zone's
  last row — whatever the live children count, the spinner-and-elapsed
  clock stays the screen's bottom row, with the wheel's range ending
  above the topmost peer row (and the live screen's prompt block tracks
  the peer rows in its erase region, so a reaped child leaves no stale
  line at the prompt).
- **The wheel's scrollable history no longer accumulates the pinned
  spinner's beat rows.** The v0.31.0 pin recorded the fresh
  spinner-and-elapsed row into the transcript on every scrolled draw, so
  each beat of a running turn stacked up as "history" the wheel carried —
  the log filled with spinner rows reading the same elapsed time again
  and again. The pinned clock is display-only: it is erased and redrawn
  with the pinned screen and never recorded, so the scrollable history
  holds the turn's output only. What the log keeps of the clock is each
  turn's final `✔ <elapsed>` outcome line.
- **Prompt re-displayed on Esc return from the scrolled view at any
  state.** The `!is_pending()` gate the v0.31.0 record left open stood
  in `app.rs:2461`: a mid-turn Esc-return redrawed nothing until the
  next agent event, leaving the bottom blockless for as long as the
  turn kept streaming. The redraw now runs in every prompt state
  (a pure seam `esc_return_redraw`, fold-verified by reinstating the
  gate), drawing the input prompt (or the approval prompt) beneath the
  streamed output while the turn keeps running, and the resumed
  indicator's clock comes back with the screen through FR-18's shipped
  tracked-turn consult.

## [0.31.0]

### Fixed

- **The running turn's spinner-and-elapsed clock no longer disappears when
  you scroll.** Two mechanisms, both repaired. The scrolled view used to pin
  the clock only while the prompt was *Pending* — a turn running at an idle
  prompt (a peer's prompt, a `/send --ask`) had no clock anywhere on the
  scrolled screen — and the pinned row was painted directly on the terminal,
  erased by any redraw. The pin now rides in the transcript: the scrolled
  view appends the fresh spinner-and-elapsed row to the session log it
  scrolls, so one wheel notch up moves the older beats as history while the
  newest is always pinned at the bottom of the screen — for as long as a
  turn runs, whatever the prompt state. The log's scrollable range ends
  above the clock row.
- **A turn that ends while you are scrolled now leaves its outcome line.**
  `finish` used to return before recording when its block was suspended
  (the scrolled view owning the screen), so returning to the bottom showed
  no `✔/✗ <elapsed>` row at all. The outcome row is now always recorded; a
  suspended finish writes nothing to the live screen — the overlay's body
  would repair over it — and the record is what the live view shows on
  return.
- **A mouse-drag selection finishes to a clipboard copy.** The copied text
  is resolved against the view offset at release, so a running turn's
  streamed output between press and release can no longer shift the copied
  range away from what was highlighted; and a press on the painted
  indicator block no longer consumes the press a drag was meant to start
  with (the toggle keeps its behaviour for a genuine hit). The `[clip]`
  report, the OSC 52 route and the empty-gesture silence are unchanged.

### Added

- **A spawned subagent reports its run state on the terminal's bottom
  line.** While agent-cli waits at the prompt, each of its live direct
  children adds one row beneath the prompt (or beneath the pinned clock, on
  the scrolled screen): the peer's name (id when unnamed), its provider and
  its operating time, refreshed at the display's own beat. The line is
  decided by the registry's liveness — a child that exits is reaped from the
  next render, no completion line, and a re-spawn reusing the name is a
  fresh row — and it is never written to the session log (a log line for a
  peer's state would outlive the peer and misreport liveness). The clock's
  row and the prompt's rows are never taken by the line; it is additive.
- **Pressing `Esc` always leaves the prompt displayed.** Returning to the
  live view from a scrolled screen mid-turn used to leave the bottom of the
  screen empty (the redraw was skipped while a turn ran, and the resumed
  progress indicator does not paint until the next agent event). The
  return now re-displays the prompt in every state — idle, pending,
  approval — reusing the redraw the other paths already make; the turn's
  clock resumes on the live screen through its standing path.

## [0.30.2]

### Fixed

- **A `strata` session now displays as `strata` everywhere, not as the codex
  wire it rides on.** The alias used to rewrite `kind` to `"codex"` during
  provider construction, so the startup banner's provider row, the registry
  entry other agents see in `agent-cli list`, the selftest stage report and
  provider error prefixes all named `codex` for a user who configured
  `kind = "strata"`. The kind is no longer rewritten: the codex provider
  serves the `[provider.strata]` slot (with the keyless Strata defaults)
  when the kind is `strata`, keeps the configured kind as its label, and
  reports it through `Provider::name` and every provider-error prefix — so
  the banner, `agent-cli providers`, `selftest`, `/list`, and the
  `provider error (...)` lines all read `strata`. A `[provider.codex]`
  table in the same file is never consulted by the alias (the v0.30.1 fix's
  guarantee, now structural: the slots are separate). Configs that set
  `kind = "codex"` are unaffected.

## [0.30.1]

### Fixed

- **`kind = "strata"` no longer inherits the `[provider.codex]` table.**
  The strata alias built its connection on the existing codex entry,
  merging field by field — so a config whose `[provider.codex]` names
  `api_key_env = "OPENAI_API_KEY"` (the documented shape) turned the
  keyless alias into a doomed OpenAI call: the session started as
  `codex` against `https://api.openai.com/v1` and failed at
  construction with `env var OPENAI_API_KEY not set`, no matter that
  strata needs no key. The alias is now composed from
  `[provider.strata]` alone plus the keyless defaults
  (`base_url http://127.0.0.1:8080/v1`, `model strata`, no key
  material), and an explicit `[provider.strata] api_key_env` still opts
  into the keyed path. Pinned by
  `strata_alias_never_inherits_the_codex_table_s_key`.

## [0.30.0]

### Added

- **Strata, the local inference engine, is a connection target.** Strata
  (github.com/Niko1221/Strata) runs the Qwen3.8-Flash-Next model on a
  gaming PC behind an OpenAI-compatible API at
  `http://127.0.0.1:8080/v1`, needing no account and no cloud. Setting
  `kind = "strata"` connects to it out of the box — a convenience alias
  of the codex provider with Strata's defaults (`base_url`
  `http://127.0.0.1:8080/v1`, `model` `strata`) filled in, and **no API
  key configured, so no `Authorization` header is sent at all**. A
  `[provider.strata]` table overrides field by field (`model`,
  `base_url`, `api_key_env`, `temperature`, `request_timeout_secs`), the
  same shape `opencode-go` uses against `[provider.opencode]`. Exposing
  the engine beyond loopback (Strata's `--host 0.0.0.0 --api-key`) opts
  into the keyed path by naming an `api_key_env`. See
  [`doc/providers/strata.md`](doc/providers/strata.md).
- **Keyless OpenAI-API connections are a capability of the codex
  provider.** `[provider.codex]` **without `api_key_env`** now connects
  with **no `Authorization` header** and no key material resolved —
  useful for any OpenAI-compatible server that requires no
  authentication.

### Changed

- **A `[provider.codex]` with no `api_key_env` no longer falls back to
  reading the `OPENAI_API_KEY` environment variable.** That silent
  fallback meant a bare codex config connected (or failed) depending on
  an env var the config never named; now an unspecified key is keyless
  by design, and a **configured** `api_key_env` whose variable is
  missing keeps failing construction with the same missing-key error as
  before — a typo'd variable name cannot become a silent unauthenticated
  request. Configs that set `api_key_env` explicitly (the documented
  shape) are unaffected.

### Fixed

- **A `[provider.strata]` table in a config file is no longer silently
  discarded.** Unknown `[provider.<x>]` tables were swallowed by a
  catch-all extras map without an error or a warning; the strata table
  now has a typed slot and is honored field by field.

## [0.29.0]

### Fixed

- **Peer prompts can no longer stall behind the idle-notification channel
  ("a received peer prompt never starts; typing a prompt revives it").**
  On an interactive session, every turn that ends while the user sits at
  an idle prompt (a peer-driven turn) left one notification in the
  8-slot idle channel; with eight undelivered notifications queued, the
  ninth turn's terminal parked the display task on an awaited send. The
  parked display task stopped consuming agent events, the event channel
  backed up, and the agent parked mid-turn with the acked peer prompt
  still queued — no marker, no error — until a manually typed prompt
  drained the stale notifications at submit and revived the pipeline
  (which is exactly the reported cure). The terminal's notification is
  now best-effort (`try_send`): a full channel already holds eight
  unwatched terminals for no Pending waiter to release, so the surplus
  drops and the display task keeps consuming forever. The display loop
  was extracted (`run_display_task`) for the pin
  `a_display_task_survives_more_unwatched_terminals_than_the_idle_channel_holds`.
- **`websearch` no longer makes an unbounded HTTP call.** A search
  endpoint that accepts and then stalls held the head of the serial turn
  — and with it every queued peer prompt — forever. The client now
  carries a 60 s total bound (connect + response + body read), the same
  shape `webfetch` has had since v0.27.0; the tool's caller-facing error
  texts are unchanged. Pinned by
  `search_exchange_times_out_on_a_stalled_endpoint`.

## [0.28.0]

### Fixed

- **A cancelled turn no longer strands the peer-prompt queue behind a
  flag only a manually typed prompt would clear.** In the field, a
  session sometimes stopped processing every received peer prompt, and
  only typing a prompt by hand brought it back: the per-turn cancel
  token stayed raised (a mid-turn `Esc` unwound the turn but never
  cleared the flag, and a `/cancel` typed while nothing was running
  raised it with no turn at all), while the queued-peer-prompt skip
  branch read that token as "the agent is stopping" — so each dequeued
  peer prompt was refused (`[info] prompt from <id> skipped: agent is
  stopping`, an honest "message not processed" reply) until the next
  manual prompt reset the flag on its way in. The skip branch now
  consults the session's genuine stopping flag — the same shared flag
  the IPC front door answers `agent is stopping; message not accepted`
  with, raised by the interactive and headless shutdown paths — and a
  cancelled turn's unwind clears the per-turn token as it lands.
  Behaviour change to note: a prompt queued behind a turn you cancelled
  now RUNS after the unwind instead of being skipped (the truthful skip
  is reserved for a session that is genuinely stopping); `/cancel` at an
  idle prompt raises nothing and only records that nothing was running.

## [0.27.0]

### Fixed

- **A peer prompt can no longer be parked forever by a turn waiting for an
  approval nobody will give.** The agent's input is strictly serial — one
  multi-tool turn at a time — so anything that wedged the current turn
  wedged the whole queue: the prompt another agent had already delivered
  sat unprocessed with no visible marker while its asker burned out its
  120 s reply window. Three wedges had no bound at all and are now closed:
  - `webfetch` built its HTTP client without any timeout, so a server
    that accepted and then stalled forever parked the turn immortally;
    the fetch is now bounded end to end (connect, response, streamed
    body — 60 s).
  - `request_approval` waited on a bare oneshot forever; a raised
    cancellation (Esc / Ctrl-C / `/cancel`) now denies the parked call
    and unwinds the turn through the normal cancelled path, letting the
    queue advance (and the queued peer prompt's turn to run).
  - A cancellation raised while the agent is idle (a second Esc during a
    draining one, or one pressed after the turn had already ended)
    armed a suppression counter no terminal event would ever consume,
    so the NEXT turn — typically the peer prompt's — was displayed as
    nothing at all: its `[info] peer prompt received` line and terminal
    `Done` both dropped, the queue looking frozen while it ran. The
    suppression is now armed only while a turn is actually in flight
    (tracked by the display task between `TurnStart` and the terminal).
- **Shutdown stops swallowing prompts.** The interactive `run` path never
  raised the server's stopping flag (only the headless `serve` path did),
  so prompts socket-acked during the shutdown window were acked into a
  queue that was destroyed unread — the sender waiting out its whole
  reply bound for an answer that could never come, and no trace in the
  log. The server now rejects prompts with `[error] agent is stopping`
  during the same window. (Prompts already sitting in the queue at the
  moment the interactive shutdown starts are a narrower residual race;
  the headless path drains them with a truthful reply.)
- **The IPC client bounds its read.** `ipc::client::send` bounded only the
  connect; a peer that accepted and never wrote its ack line hung the
  sender indefinitely. The reply-line read is now timed out, matching
  the sender tiers' own bounds.

## [0.26.0]

### Added

- **`/send` speaks the same delivery language as the `send_to` tool.** The
  REPL command accepts `--report` / `--ask` / `--prompt` either side of the
  peer name (`/send bob --report done`, `/send --ask alice why?`). A report
  is added to the peer's conversation without costing it a turn — and when
  the peer predates that message it is re-delivered as a prompt with the
  say-so (the tool's fallback, now shared code) — while an `ask` sends a
  prompt with a reply socket and prints the peer's answer the moment it
  arrives, on a background runner that leaves the prompt free while the
  answer is on its way (the 120 s bound and the registry-backed failure
  text, `peer <peer> stopped before replying (…)`, come along from the
  tool). The default (`prompt`) is byte-for-byte what `/send` always did,
  and both surfaces now share one `resolve`, one `deliver_report` and one
  ask runner.
- **A mouse gesture that copied nothing prints nothing.** A click, or a
  drag over no characters, used to answer with `[clip] nothing selected`;
  it now stays silent, while real copies and failures keep their report
  lines.

### Changed

- **The spinner's visibility for socket-received work is pinned and
  documented.** A prompt another agent sends over the socket opens the
  same progress indicator a typed prompt does (the indicator starts on
  the turn marker, which a peer prompt's turn emits like any other); a
  peer *report* runs no turn, so its receipt line remains its only
  feedback. The behaviour was verified end to end and is now stated in
  `doc/usage.md` rather than implied — no code change was needed.

## [0.25.0]

### Fixed

- **The interactive input path no longer reads the terminal through
  overlapping workers.** Two intermittent session defects — mouse input
  occasionally surfacing as escape-sequence-like text (`0;…;…` fragments on
  the prompt line), and typing occasionally getting heavy until input stops
  registering — shared one root: crossterm 0.27 funnels every
  `event::poll`/`read` through a single global reader (its timed `poll`
  gives up with `Ok(false)` on a lock miss; `read()` takes the lock with no
  timeout and can block inside the underlying tty read), while the REPL
  spawned a fresh `spawn_blocking` polling task every loop iteration, then
  drained events on the loop thread itself, and queried the cursor
  position synchronously during a turn — several consumers racing one
  reader. Under heavy output the delivered keystrokes lagged at the
  poll-timeout beat and could stop arriving entirely when a blocking read
  parked behind another consumer's; the shared parser desynchronized
  enough for mouse-report fragments to fall through to character
  conversion and into the editor buffer.
  (`crossterm`'s own issue tracker acknowledges the cursor/event mixing as
  the race behind the position timeouts.)
- **A single pump thread now owns every terminal read of the session**
  (`run_input_pump`): it polls, drains everything immediately available —
  the same batch discipline the per-iteration drain had, so a wheel burst
  still repaints once — and forwards events to the async loop over a
  bounded channel that is also its retirement signal. The loop
  receives instead of polling, coalescing queued events with
  `try_recv`, so event order and the burst behaviour are unchanged.
- **The cursor query during a click on the reasoning block is routed to
  the pump as well**: `cursor::position()` touches the same global
  reader as the event calls, so the question is asked from the pump's
  thread between its own poll cycles. The reply is bounded by a 3-second
  wait whose expiry maps to the same `Err` fallback the direct call
  answered with; the click semantics — hit test, fall-through to
  selection, and the face-value fallback — are unchanged.
- **Tests**: three new tests pin the pump contract — canned events
  forwarded in arrival order with a clean retirement on channel close, a
  cursor query answered between the pump's own poll cycles, and a failing
  query surfaced as the documented error — with the pump's poll/read and
  position operations injectable so the tests run without a terminal.
  Suite **586 unit + 6 integration, 0 failed**; clippy unchanged at the
  8 pre-existing warnings. The previously-shipped mouse features (wheel
  scrollback, drag-to-copy) and all key contracts keep their test
  coverage.
- Verified in a scripted pty session: split mouse-report bursts and
  keystroke bursts during busy output keep the session responsive, the
  editor content clean (no report fragments rendered or submitted), and
  `/quit` working. The two defect timings themselves are rare races and
  could not be provoked on demand in a short scripted session — the fix
  removes the overlap they raced for, by construction.

## [0.24.0]

### Changed

- **A provider stream that fails mid-body is attributed.** The message that a
  failing provider stream surfaces — reqwest's bare `error decoding response
  body` — is now prefixed with the provider and model:
  `provider stream ended mid-body (provider ollama, model <model>): …`, with
  the original text kept verbatim at the end so existing greps keep working.
  The stream-failure branches of all five providers (claude, claude-code via
  its own prefixes, codex, ollama, opencode, llama.cpp) carry the context the
  bare text lacked, and `AgentEvent::Error` is written to the conversation
  log (`"kind":"error"`) so a failed turn leaves a trace even when nobody is
  watching the session.

### Added

- **A graceful drain on stop.** Raising a shutdown (IPC `Shutdown`,
  SIGINT/SIGTERM) used to abort the agent task after 500 ms: the in-flight
  turn was dropped silently, prompts queued behind the busy turn were
  destroyed without confirmation, and a parent waiting in `delivery="ask"`
  paid the full 120 s for nothing. Now: the IPC server rejects new
  `prompt` / `context` deliveries while stopping (`error: agent is stopping;
  message not accepted` — senders learn immediately instead of pretending a
  delivery succeeded), the in-flight turn closes cleanly via the cancel
  path, everything still queued is answered with a truthful `PromptReply`
  (`message not processed: the agent was cancelled`, or
  `turn was cancelled; no answer was produced` for the turn that was
  interrupted), and the abort remains only as a safety net behind a 10 s
  drain window.
- **`stop` and `send_to` report what actually happened.** `agent-cli stop` /
  `/stop` / the `stop_agent` tool now report `stopped: <id>` only after the
  registry entry is gone (IPC acknowledges receipt, not exit — they used to
  print `stop requested:` and call it done; the poll window is 6 s, shorter
  than the drain), and `delivery="ask"` failures name the gap:
  `peer <peer> stopped before replying (<why>)` when the registry no longer
  resolves the peer, with the plain timeout text kept when it is still
  registered.

## [0.23.0]

### Added

- **A project can state the role of the agent that runs in it:
  `.agent-cli/persona.md`.** When that file exists, agent-cli loads it as its
  own persona — interactive `run`, headless `serve`, and detached children
  alike, since a child inherits the launcher's working directory. It joins the
  resolution order directly above the built-in default: `--persona` →
  `[runtime] persona_file` → `<agents_dir>/<name>.md` →
  `.agent-cli/persona.md` → built-in default, so every input that resolved to a
  persona before resolves to the same one now, and a spawned `--name alice`
  keeps `alice`'s role rather than the directory's.
  - Discovered, not requested: an absent file falls through (as the
    `<agents_dir>/<name>.md` convention does), and a bare `.agent-cli`
    directory is not a match. Only the current working directory is checked —
    no walk toward the repository root, the same rule `.agent-cli/config.toml`
    follows.
  - A file that exists but cannot be loaded is an **error naming the path**
    (`project persona <path>: ...`) rather than a silent fall-back to the
    built-in default.
  - The project persona in use is reported at startup, and `/persona` shows it
    on the `source` line; `/reload-persona` re-reads the same path, including a
    `persona.md` created after startup.
  - The file is an ordinary persona file: `role` / `skills` / `description` /
    body, `model` / `temperature` overrides and the
    `allowed_tools` / `denied_tools` filters all behave as documented.

## [0.22.0]

### Fixed

- **Layered configurations no longer fail with `duplicate field 'bash' in 'tools'`.**
  One key written under both of its spellings — `[tools.bash]` and the legacy
  `[tools.shell]`, or `[permissions] default_mode` and the legacy `defaultMode` —
  in different layers (a project overlay over the user-level file) or within one
  file made every command exit with a TOML parse error that named only the
  field. Each layer is now normalized to the canonical spelling before the
  merge, so the project overlay overrides the user-level file regardless of the
  spelling either used; each rename is reported at load, and a merged
  configuration that still fails names the chain it was merged from.

## [0.21.0]

### Added

- `agent-cli doctor` now reports the clipboard route a copied selection takes
  — the configured `[ui] copy_command`, or OSC 52 — and for OSC 52 the
  prerequisites of an actual arrival: inside tmux the two settings that
  deliver the two forms, outside tmux the note that the `[clip]` line
  confirms the send rather than the arrival.

### Fixed

- **Mouse-selection copies now have a route to the clipboard inside tmux.**
  Inside tmux only the DCS-passthrough-wrapped OSC 52 form was written, and
  tmux ≥ 3.3 has the pane option `allow-passthrough` **off** by default, so the
  sequence was dropped before it reached the outer terminal while `[clip]
  copied … via osc52` reported success. Both forms are now written for one
  copy — the bare form (tmux re-emits it to the outer terminal when
  `set-clipboard` is `on`, which its own terminfo view normally supports via
  the `Ms` capability) and the wrapped one (delivered when `allow-passthrough`
  is `on`) — carrying the same payload, so one `set -g` of either option puts
  a paste within reach. Under the stock defaults tmux still delivers neither,
  which no emission can change; `agent-cli doctor` reports both settings and
  the `[ui] copy_command` way out. Outside tmux the emission is unchanged.

## [0.20.0]

### Added

- **`[permissions]` — per-call allow / deny rules for tool calls.** Two lists of
  `tool` / `tool(pattern)` rules in `config.toml`, so "git is fine, `rm -rf ~`
  never" can be written down instead of being answered one y/N prompt at a time.
  Until now the only gates were whole-tool (`[tools] enabled`, persona
  `allowed_tools` / `denied_tools`) and all-or-nothing (the approval prompt).
  - Three pattern shapes: `bash(git:*)` matches a command's leading words,
    `webfetch(domain:github.com)` matches the URL's host, and anything else is a
    glob over the tool's one gated argument — `command` for bash/monitor,
    `file_path` for read/write/edit, `path` for glob/grep (never their *search*
    `pattern`), `peer` for send_to/stop_agent.
  - Path patterns match the path as written **and** resolved, so `read(.env*)`
    is not defeated by `./.env`.
  - Tool names match case-insensitively and ignoring `_`, so rules copied from a
    Claude Code `settings.json` work unedited. A name agent-cli does not have is
    inert and **reported**, not fatal; so is a pattern on a tool with no gated
    argument, an unparseable rule, and a `default_mode` with no equivalent
    (`acceptEdits`). Nothing is silently dropped.
  - `default_mode` = `"ask"` (default) / `"allow"` / `"deny"`. With no
    `[permissions]` section at all, behaviour is unchanged.
  - New REPL command **`/permissions`** listing the rules in force, the config
    layer each came from, the effective mode and any warnings. `agent-cli
    doctor` reports the same.
  - The rules are a guardrail against mistakes, **not a sandbox**: only the
    leading words of a command are inspected, so `bash(rm:*)` does not stop
    `/bin/rm`, `sh -c rm`, or `cd x && rm -rf /`.
- `--config` is now **repeatable**; several occurrences layer left to right. A
  single `--config` still means that file alone.

### Changed

- **Configuration is layered instead of exclusive.** `~/.config/agent-cli/config.toml`
  is the base and `./.agent-cli/config.toml` overlays it key by key. Previously
  a project-local file **replaced** the user-level one outright, so every key it
  did not mention silently reverted to a built-in default. Tables merge
  recursively; scalars and arrays are replaced; `permissions.deny` /
  `permissions.allow` **union**, so a project file cannot delete a machine-wide
  deny rule by redefining the list.
  - If you have both files today you will start seeing user-level keys that the
    project file does not override. `agent-cli config path` and `agent-cli
    doctor` now print every layer, lowest first.
  - `DEFAULT_CONFIG` is generated only when **no** config file exists anywhere; a
    project file no longer causes a user-level one to be created.
- **A detached agent inherits its parent's whole config chain**, one `--config`
  per layer, rather than the top layer alone. Without this a child would lose
  the base layer and any machine-wide `[permissions] deny` with it — running
  under weaker rules than the agent that spawned it, with nothing to say so.
- **A `[permissions] deny` outranks tool auto-approval.** `/auto on`,
  `--auto-approve-tools` and `[runtime] auto_approve_tools = true` no longer let
  a denied call through. A deny list that a flag can switch off is not a deny
  list — and `agent-cli serve` auto-approves unconditionally, so a deny is the
  only gate it has. Nothing else about `/auto` changes.

### Removed

- `.agent-cli/settings.json`. It was a copy of `.claude/settings.json` committed
  to the repository, and **no line of code read it** — a file whose ten deny
  rules never denied anything. The rules worth keeping are now commented worked
  examples in `example/config.example.toml`, in agent-cli's own tool names.
  `.claude/settings.json` is untouched and keeps working for Claude Code.

### Fixed

- `cargo test` is green under the default parallel runner again. One test failed
  intermittently because the process-wide session transcript is written by every
  `raw_*` REPL writer, so any test exercising a printing path appended to
  whatever transcript another test had installed. Recording is now gated on the
  installing thread under `cfg(test)`, which closes the gap at the source rather
  than asking every indirect caller to take a lock it does not know about.

Docs updated: `doc/config.md` (§1 rewritten for the chain and the merge, §2 and
§3 tables, new §12), `doc/tools.md`, `doc/personas.md`, `doc/usage.md`,
`doc/architecture.md`, `doc/troubleshooting.md`, `README.md`, `README_ja.md`,
`CONTRIBUTING.md`, `example/config.example.toml`, `/help`.

## [0.19.0]

### Added

- Select a range of the session log with the mouse and **copy it to the clipboard**.
  - Press the left button over the log and drag: the range is highlighted as you go, and releasing copies it. It works in the live view and while scrolled back, and the prompt keeps its text, its cursor and its editability throughout.
  - What lands on the clipboard is **plain text**: the colours are stripped and the terminal's wrapping is undone, so a line that took three rows on screen pastes as the one line it was. Several lines paste as several lines.
  - The text travels by **OSC 52**, so it reaches the clipboard of the machine you are *looking at* — over SSH and from inside a container, where a clipboard helper on the far end would be useless. Inside tmux the sequence is wrapped in tmux's passthrough automatically. `[ui] copy_command` pipes the text to a command (`wl-copy`, `xclip -selection clipboard`) instead, for terminals that refuse OSC 52.
  - One line reports the outcome — `[clip] copied 3 lines (214 bytes) to the clipboard via osc52` — never the text itself. A click copies nothing and says so. A selection over ~74 KB is **refused with its limit named** rather than truncated: OSC 52 is fire-and-forget, so a half-copy would be indistinguishable from a whole one, and a failing `copy_command` is reported rather than silently retried through the terminal.
  - `[ui] mouse_select = false` keeps the wheel scrollback and leaves dragging to the terminal; `[ui] mouse_scroll = false` still turns off all of it. `Shift`-drag is untouched and still gives the terminal's own selection.
  - This is what mouse reporting had taken away: it has been on for the whole session since v0.14.0 so the wheel could scroll, which meant a drag never reached the terminal. Four documents told the user to hold `Shift` and left it there; they now describe the selection agent-cli makes itself, with `Shift` as the terminal's override rather than the only way.
  - Docs updated: `README.md`, `README_ja.md`, `doc/usage.md`, `doc/config.md`, `doc/architecture.md`, `doc/troubleshooting.md`, `example/config.example.toml`, the `DEFAULT_CONFIG` template and the REPL's `/help`.

## [0.18.0]

### Fixed

- OpenCode Go was unreachable. The Go endpoints now require every request to carry a stable `x-opencode-session` header so the gateway can route it and reuse its prompt cache; agent-cli sent none, so *every* Go request came back `HTTP 400 MissingSessionID` before a model was reached — both wire formats, every model, with a valid key. Cloud requests now carry a `ses_<ulid>` minted per agent process (stable across a conversation, distinct between agents, pinnable with `[provider.opencode] session_id`), plus the `User-Agent: agent-cli/<version>` OpenCode asks clients to identify themselves with. Local mode is unchanged and sends neither.
- The `opencode-go` shortcut pointed at a model the Go endpoint does not serve. Go's catalogue is open-weight models only — `claude-*` is on `.../zen/v1`, not `.../zen/go/v1` — so the defaults now resolve to `api = "openai"` and a served model instead of `api = "anthropic"` / `claude-sonnet-4-5`. Configs that set `api` or `model` explicitly are unaffected; those that did not could not complete a turn.
- A model the endpoint does not serve was reported as a revoked API key. `ModelError` arrives with HTTP 401, which hit the key hint; it now points at `GET {base_url}/models`, and a missing session id explains itself instead of arriving hintless.
  - Verified against a **v0.17.0** binary as the control: the config that fails there with `400 MissingSessionID` completes a full five-stage `selftest` on both wire formats here, and a bare `kind = "opencode-go"` config works with no edits. Non-Go Zen and local mode produce identical output on both binaries.
  - Docs updated: `README.md`, `README_ja.md`, `doc/providers/opencode.md`, `doc/config.md`, `doc/troubleshooting.md`, `example/config.example.toml`.

## [0.17.0]

### Fixed

- The configuration templates never mentioned the `spawn` tool. It has been opt-in since v0.4.0, but `example/config.example.toml` and the template `agent-cli` writes on first run listed only the default tools, so there was no way to learn from them that an agent can create peers of its own — or that `[spawn]`'s limits do nothing until it is enabled. Both now say so, and `doc/config.md`'s `[tools] enabled` default was two releases stale (missing `list_agents` and `stop_agent`).

### Added

- Peer results as context — a child can report a finished result to another agent **without costing it a turn**.
  - `send_to` gains `delivery`: `"prompt"` (the default, unchanged — the peer answers it in its own session), `"report"` (added to the peer's conversation, **no turn, no answer**) and `"ask"` (wait for the peer's answer, what `wait_reply: true` has always done). `wait_reply` keeps working as an alias, so existing calls and personas are unaffected.
  - Until now every peer message was a prompt, and a prompt runs a turn: a result delivered with no `reply_to` made the receiver call the provider and compose an answer that had no recipient. With four children reporting in, that was four wasted inferences. A report is recorded and nothing else happens.
  - The arrival is visible without being noisy: one line — `[info] peer report from worker (agent-01J…): 4213 characters added to the conversation` — while the text goes into the conversation, where the model can use it, and into the conversation log in full.
  - A report is attributed with the same header shape a peer prompt has (`[peer report from <name> (<id>)]`), so an agent that receives several can tell which child sent what.
  - New `IpcMessage::Context { from, from_name, text }`. The seven existing messages keep their exact wire shape — a byte-level test pins each one — and an agent-cli that predates this message answers with a parse error and stays up, which the tool uses as the signal to resend the text **as a prompt** and say so, rather than failing the sender's turn. Verified against a v0.16.0 binary.
  - This makes the fan-out pattern practical: `spawn` a child per task with its task as the initial prompt, tell each to report back, and ask the parent once to combine the results. Tool calls within a turn still run sequentially, so this removes the need to wait rather than making waiting concurrent.
  - Docs updated: `README.md`, `README_ja.md`, `doc/tools.md`, `doc/usage.md`, `doc/architecture.md`, `doc/troubleshooting.md`.

## [0.16.0]

### Fixed

- Documentation corrections found by an audit of the doc set against the code.
  - **The tool-approval prompt**: `doc/usage.md` and `doc/troubleshooting.md` said `Esc` **or** `Ctrl+C` denies the pending tool. Only `Esc` does; `Ctrl+C` keeps its ordinary meaning there and exits agent-cli on an empty line.
  - **Mouse reporting** was still described as v0.13.0 behaviour in four places (`doc/usage.md`, `doc/config.md`, `doc/architecture.md`, `doc/troubleshooting.md`): with the wheel scrollback on (the default since v0.14.0) reporting is enabled for the whole session, not only while a turn runs, and `[ui] mouse_scroll = false` — not `show_thinking = "hidden"` — is what turns it off.
  - **`example/config.example.toml`** was two releases behind while three documents claimed it covered every section: `[shell]`, `[mcp]` / `[[mcp.servers]]`, four of the five `[ui]` keys and `[runtime] commands_dir` were missing, and two provider model ids did not exist anywhere else in the project. The `DEFAULT_CONFIG` template gained `[tools.websearch]` and `[runtime] group` for the same reason.
  - **The REPL's `/help`** now covers `!<command>`, `Tab` completion, the mouse-wheel scrollback and what `Esc` means, instead of listing commands alone; one line of it was printed without the raw-mode carriage return and stair-stepped.
  - `doc/architecture.md`'s module tree was missing `theme.rs`, `scroll.rs`, `shell.rs` and `tools/spawn.rs`; `doc/config.md` advertised a `[provider.opencode-go]` table the code does not model; both READMEs' key tables omitted `Enter`, the arrows, `Backspace`/`Delete` and `Tab`, and still described the command hint as inline when it is a row above the prompt.
  - `CONTRIBUTING.md`'s documentation rules now name every file a feature PR must touch — including `README_ja.md`, `doc/architecture.md`, both config templates and `/help` — and say to correct stale statements rather than only adding new ones, which is how each of the defects above arose.

### Added

- Child-agent management — an agent can now see and stop the agents it created, and autonomous creation is bounded.
  - Two new tools, both **enabled by default**: `list_agents` reports the agents this one created (id, name, provider/model, group, depth, and whether each is a direct child or a deeper descendant), and `stop_agent` shuts one down through the same graceful path as `agent-cli stop`.
  - An agent reaches **only its own tree**. A sibling, the agent that created it, itself, and anything from another session are refused with a reason — so an agent can undo what it did and nothing more. That is what makes stopping safe to enable by default; `spawn` stays opt-in. `agent-cli list` / `stop` / `groups` remain the unrestricted view for a person.
  - New `[spawn]` section bounding the **`spawn` tool**: `max_children` (default 4) live direct children per agent and `max_depth` (default 2) generations of tool-spawned agents. At either limit the tool returns an error naming the limit, its configured value and the current count, and creates nothing; stopping a child frees a slot immediately, and `0` for either disables autonomous creation. The limits exist because a detached peer runs headless — it auto-approves its own tool calls — and inherits the same config file, so a `spawn`-enabled agent produced `spawn`-enabled children with nothing counting the result.
  - `agent-cli spawn`, `/spawn`, `list`, `stop`, `groups` and every IPC message behave exactly as they did — verified against a v0.15.0 binary. The limits bind the autonomous path only: a peer a person starts is the root of its own tree.
  - Registry entries now carry `ancestors`, the chain of agents that created them (root first). The whole chain rather than just the parent, so that when an agent in the middle exits its children are still attributable to the tree that created them. Entries written by earlier versions load as roots, and an agent a person started serialises exactly as before.
  - Internally: a new `swarm.rs` holds the policy as one pure function; lineage travels to a new peer through the environment, never the command line.
  - Docs updated: `README.md`, `README_ja.md`, `doc/tools.md`, `doc/config.md`, `doc/usage.md`, `doc/architecture.md`, `doc/troubleshooting.md`, and both config templates.

## [0.15.0]

### Added

- `!` shell commands — typing `!<command>` at the prompt runs it in the shell straight away, as Claude Code's bash mode does.
  - No approval prompt and no round trip through the model: it is your own command, so it is not subject to the tool-approval gate or to `[tools] enabled`. The model's own shell access is still the `bash` tool, unchanged.
  - The output **streams as it is produced**, so a long `!cargo build` shows progress; it is ordinary session output, so it wraps, colours and scrolls back with the mouse wheel like everything else. A non-zero exit is reported as `[shell] exit <code>`; a successful command shows nothing but its own output.
  - The command and its output are then **handed to the model as context** without starting a turn — nothing is sent to the provider until you ask something — so `!git diff` followed by "why did this break?" works without pasting. A new `AgentInput::Context` is the only input that appends to the conversation without running a turn; the conversation log records the command too.
  - While the line being typed starts with `!` the prompt is drawn in yellow, so the shell mode is visible before Enter. The line enters the input history like any other.
  - `Esc` / `Ctrl+C` cancels a running command and hands the prompt straight back; the whole process group is signalled, so nothing is left behind. `[shell] timeout_ms` (two minutes by default) stops one that overruns, and a `/quit`, `Ctrl+D` or `SIGTERM` shutdown stops it too.
  - **Only a line you typed can run a command**: a peer agent's prompt is wrapped before it reaches the REPL's classification, so it is always text. This is structural, not a check.
  - New `[shell]` section: `enabled` (default `true`), `timeout_ms` (`120000`), `max_output_kb` (`256`, bounding only the copy the model receives — the screen shows everything) and `context` (`true`). With `enabled = false` a `!` line is an ordinary prompt again and the output is byte-identical to v0.14.0.
  - Not a terminal: stdio is piped and stdin is closed, so interactive and full-screen programs (`vim`, `less`, `top`, `ssh`) are out of scope, and each `!` is its own `bash -lc`, so `cd` does not persist between commands.
  - Internally: a new `shell.rs` module holds the pure line classification, the runner and the context rendering. No new dependency; Linux-only as before.
  - Docs updated: `README.md`, `README_ja.md`, `doc/usage.md`, `doc/config.md`, `doc/architecture.md`, `doc/troubleshooting.md`.

## [0.14.0]

### Added

- Mouse-wheel scrollback — turning the wheel scrolls the session log while the **prompt line stays where it is**.
  - The pinned prompt keeps the text you had typed and the cursor where it was, and stays editable while you read: typing, `Backspace`, the arrows and history navigation all redraw it in place. Scrolling back to the bottom returns to the live view, and so do `Esc` and submitting the line with `Enter`.
  - It works during a turn as well: output arriving meanwhile is kept but does not move the view, and the spinner with its elapsed time is pinned at the bottom of the screen. The wheel was previously swallowed while a turn ran, since mouse reporting was on only for the clickable reasoning block — clicking it still toggles that block on the live screen.
  - The keyboard is unchanged: `↑` / `↓` stay on the input history, the arrows stay in the line being edited, and `Esc` / `Ctrl+C` still cancel a turn once the view is back at the bottom (the first `Esc` returns from the scrolled view).
  - New `[ui] mouse_scroll` (default `true`) and `[ui] scrollback_lines` (default `2000`). Either `mouse_scroll = false` or `scrollback_lines = 0` disables it completely, and the output is then byte-identical to v0.13.0; the feature also requires stdin and stderr to be interactive terminals, so piped output and `agent-cli serve` are untouched.
  - While it is on the terminal reports mouse events to agent-cli, so selecting text — and the terminal's own scrollback — need the usual `Shift` override.
  - The scrolled view is drawn on the terminal's alternate screen, so returning to the live view restores the screen, and the terminal's own scrollback, exactly as they were.
  - Internally: a new `scroll.rs` module keeps the session transcript (recorded at the four `raw_*` writers, bounded, excluding anything the display erases) and the pure viewport arithmetic, including an SGR-aware wrap so a styled line can be re-wrapped without breaking a colour. No new dependency; Linux-only as before.
  - Docs updated: `README.md`, `README_ja.md`, `doc/usage.md`, `doc/config.md`, `doc/architecture.md`, `doc/troubleshooting.md`.

## [0.13.0]

### Changed

- The `[tool-result …]` lines, the spinner and its elapsed time (with the `… +N more` markers) and the slash-command hint above the prompt are now **dark yellow** instead of dimmed grey — they are secondary, but they still have to be readable. The reasoning rows, the tool arguments, `[cancelled]` and the `/history` listing keep their grey.
- The startup information under the `agent-cli ready` banner — `id`, `name`, `provider`, `features`, `role`, `skills` and the `/help` hint — is no longer dimmed: it is printed in the terminal's default foreground. The banner line itself stays magenta and bold.

## [0.12.0]

### Changed

- `agent-cli update` now builds from **`main`** when `--ref` is not given — a bare `agent-cli update` is exactly `agent-cli update --ref main`. Previously it targeted the latest published GitHub release.
  - Because a branch carries no version to compare against, the update always rebuilds; the "already up to date" shortcut no longer applies to the default path. `agent-cli update --check` still reports the running version against the latest **release** and changes nothing.
  - A published release is no longer needed for an update to work, and a failed GitHub lookup no longer blocks it — the banner just reads `(latest: unknown)`.
  - Pin a release with `--ref v0.11.0`; any other branch or tag still works as before.

### Added

- Terminal colour scheme — the REPL is now colour-coded with the ANSI 16 colours, so input, activity and status are told apart at a glance.
  - Cyan bold for the prompt symbol and `[tool-call] <tool>`; grey for tool arguments; grey dim for `[tool-result]`, reasoning, the spinner, the elapsed time and the `… +N more` markers; magenta bold for the `[answer]` marker and the startup banner; green bold for `✔ <elapsed>`; red bold for `✗ <elapsed>` and `[error]`; blue for `[info]` / `[auto]`; yellow bold for `[tool approval]` and `approve? [y/N]:`; dim for `[cancelled]`, the `/history` listing and the command hint above the prompt.
  - **The answer body is deliberately left uncoloured** — it is the longest thing on screen.
  - New `[ui] color` (default `"auto"`): `"auto"` colours a stream only when it is an interactive terminal, `NO_COLOR` is unset or empty and `TERM` is not `dumb`; `"always"` forces colour even when redirected; `"never"` disables it. Unknown values fall back to `"auto"`.
  - stdout and stderr are decided independently, so `agent-cli run > answer.txt` from a terminal writes a clean file while the on-screen status display stays coloured. `agent-cli serve` is never coloured.
  - Only ANSI 16 foreground colours are used — no background, no `reverse`, no 256-colour — so the terminal's own palette decides the shades and the scheme works on light and dark backgrounds.
  - With colour off, the output is byte-identical to v0.11.0 on every path. Layout is untouched: styling is applied only after each line has been measured, cut and wrapped, and each row carries its own self-closing sequence, so truncation, the prompt's cursor column and the progress indicator's erase are unaffected.
  - Internally: a new `theme.rs` module maps a `Role` (what a piece of text is) to a colour and attributes. No new dependency; Linux-only as before.
  - Docs updated: `README.md`, `README_ja.md`, `doc/usage.md`, `doc/config.md`, `doc/architecture.md`, `doc/troubleshooting.md`.

## [0.11.0]

### Added

- Turn progress indicator — while the agent works, the REPL shows what is being executed on one line and, directly beneath it, a spinner with the elapsed time; the turn ends as a single `✔ <elapsed>` line.
  - The line above the spinner describes the current activity: the question you submitted, then each tool call. While the indicator is on, a `[tool-call]` line is cut to a single terminal row with `…`, so raw arguments no longer push the display around.
  - The spinner row is redrawn in place ten times a second (`0.4s` → `12.4s` → `2m03s`) and is cut to the terminal width, so it never wraps. It is drawn only from the start of a fresh row, leaving streamed text untouched, and is erased before any other output.
  - A finished turn leaves `✔ <elapsed>`; a failed one `✗ <elapsed>`. A turn stopped with `Esc` still prints `[cancelled]` and leaves no mark. The indicator steps aside for the tool-approval prompt and resumes once it is answered.
  - New `[ui] show_progress` (default `true`) turns it off. It is drawn only when stdin and stderr are both terminals, so piped output, redirects and `agent-cli serve` are unchanged, as is every path with the setting disabled.
  - The model's reasoning is shown **live under the spinner**, the last 10 rows at a time with a `… +N more (click to expand)` marker. Clicking the block with the mouse switches to as much of the reasoning as the screen can hold and clicking again collapses it; the choice carries over to later turns. The block belongs to the running turn and is cleared when it ends — the full reasoning is still written to the conversation log.
  - Tool results are cut to five rows on screen while the indicator is on, ending in `… +N more lines`, so a large `bash` output no longer pushes the spinner down the screen. This is a display change only: the model still receives the full result and the conversation log keeps it.
  - Mouse reporting is enabled only while a turn is running, and only when reasoning is shown (`[ui] show_thinking` other than `"hidden"`); while it is on, selecting text needs the terminal's usual Shift override. With `show_progress = false` the previous inline `[thinking]` output is unchanged.
  - Internally: a new `AgentEvent::TurnStart` marks the turn boundary and prints nothing. No new dependency; Linux-only as before.
  - Docs updated: `README.md`, `README_ja.md`, `doc/usage.md`, `doc/config.md`, `doc/architecture.md` (§3.1), `doc/troubleshooting.md`.

## [0.10.0]

### Added

- `Esc` during execution returns to the prompt — pressing `Esc` (or `Ctrl+C`) while the agent is streaming a response, running a tool, or waiting for tool approval stops the turn and hands the prompt straight back.
  - The prompt never waits for the agent: the REPL prints `[cancelled]`, leaves the `Pending` state and redraws immediately, and accepts the next input at once. At the approval prompt, `Esc` also denies the pending tool (`Ctrl+C` keeps its usual clear-line / exit meaning there); at an idle prompt both keys behave exactly as before.
  - A shared cancellation token (`AtomicBool` + `Notify`) is observed by `process_turn` at every await point — the tool-iteration boundary, the provider stream (a `biased` `select!`, so the response body read is dropped mid-stream) and the tool invocation (an already-running tool is abandoned). The turn then ends with exactly one `Done`.
  - The conversation stays usable: every tool call left without a result is recorded as `cancelled by user`, so the assistant message's `tool_calls` stay balanced and the next prompt is still a valid request. The partial answer is kept in history.
  - The cancelled turn's remaining output is discarded instead of printing over the new prompt, and its completion no longer releases a later turn from `Pending`.
  - `/cancel` now raises the same signal — it stops an in-flight turn (e.g. one started by a peer prompt) rather than only requesting it.
  - Not affected: a process a tool already spawned is not killed; it ends on its own `[tools.bash] timeout_ms`. No new dependency; Linux-only as before.
  - Docs updated: `README.md`, `README_ja.md`, `doc/usage.md`, `doc/config.md`, `doc/architecture.md` (§3.1), `doc/troubleshooting.md`.

## [0.9.0]

### Added

- MCP HTTP/SSE transport — MCP servers can now be reached over **Streamable HTTP** (a URL), in addition to stdio.
  - A `[[mcp.servers]]` entry with `transport = "http"` and a `url` connects over HTTP: agent-cli POSTs JSON-RPC and accepts either a single `application/json` reply or a `text/event-stream` (SSE) reply, selecting the message matching the request id. It captures the `Mcp-Session-Id` returned by `initialize` (and the negotiated protocol version) and echoes them on subsequent requests, sends static `headers` and an `api_key_env` Bearer token, and ends the session with a best-effort `DELETE` on shutdown.
  - New per-server config keys: `url`, `headers`, `api_key_env` (http); `command`/`args`/`env`/`cwd` remain stdio-only. HTTP servers register and behave identically to stdio ones (`mcp__<server>__<tool>`, same approval gate, same fail-soft skip-on-error).
  - `McpClient` is generalised over an `McpTransport` seam (`StdioTransport` + new `HttpTransport` in `src/mcp/http.rs`); the handshake / `tools/list` / `tools/call` logic is shared. Reuses `reqwest` and the existing `SseAccumulator` — no new dependency. Only single-endpoint Streamable HTTP is supported (no legacy two-endpoint HTTP+SSE, no OAuth, no server→client listen stream); Linux-only.
  - Docs updated: `doc/config.md`, `doc/usage.md` (Remote (HTTP) servers), `doc/architecture.md` (§8.3), `doc/troubleshooting.md`, `README.md`, `README_ja.md`.

## [0.8.0]

### Added

- MCP client — agent-cli can now access external **Model Context Protocol (MCP) servers** and offer their tools to the agent.
  - Declare servers in a new `[[mcp.servers]]` config section (`name`, `command`, `args`, `env`, `cwd`, `enabled`, `transport`) with an optional `[mcp] init_timeout_ms`. On `run` / `serve`, each enabled server is launched over **stdio**, the MCP handshake runs (`initialize` → `notifications/initialized` → `tools/list`), and every discovered tool is registered under a namespaced name **`mcp__<server>__<tool>`** so it never collides with a built-in or another server.
  - MCP tools flow through the normal agent loop and approval gate; invoking one forwards to the server's `tools/call` and flattens the result (an MCP `isError` becomes a tool error, not a hard failure). A server that fails to launch, handshake, or list within `init_timeout_ms` is logged and **skipped** — startup never aborts on a bad server, and server subprocesses are terminated on shutdown.
  - New `agent-cli mcp list` subcommand connects to the configured servers and lists their tools; `agent-cli doctor` gains an MCP section reporting each server's reachability and tool count.
  - Only the stdio transport and MCP tools are supported (HTTP/SSE and resources/prompts are not); Linux-only. No new dependency (JSON-RPC over `tokio::process` + `serde_json`); the `Tool` trait's `name`/`description` now return `&str` to carry runtime-discovered names (built-ins unchanged).
  - Docs updated: `doc/config.md` (`[mcp]` / `[[mcp.servers]]`), `doc/usage.md` (MCP servers), `doc/architecture.md` (§8.3), `doc/troubleshooting.md` (MCP Issues), `README.md`, `README_ja.md`.

## [0.7.0]

### Added

- Self-update — a new `agent-cli update` subcommand upgrades an installed agent-cli to the latest released version.
  - Since agent-cli ships no prebuilt binaries (installation is a source build via `cargo install`), the update is also a source build: it looks up the latest GitHub release (`releases/latest`, falling back to `tags`), compares it to the running version, and — if newer — runs `cargo install --git <repo> --tag <version> agent-cli --root <prefix>` into the running binary's install prefix (derived from `current_exe()`), then verifies the new `--version`. Needs the Rust toolchain (`cargo`); Linux-only.
  - Flags: `--check` (report current/latest/availability and exit without changing anything — script/CI-safe), `--force` (reinstall even when already up to date, and allow a same/older `--ref`), `--yes` (skip the confirmation prompt; on a non-TTY the command refuses without it), and `--ref <tag|branch>` (build from a specific ref instead of the latest release — e.g. `--ref main` before a release is tagged).
  - Version comparison is a small hand-rolled semver (no new dependency); the network/`cargo` edges wrap a pure, unit-tested core (semver, repo-slug, tag extraction, prefix derivation).
  - Docs updated: `doc/usage.md` (Updating), `doc/architecture.md` (§8.2), `doc/troubleshooting.md` (Update Issues), `README.md`, `README_ja.md`.

## [0.6.0]

### Added

- Group identifier for launched agents — agents that are launched together (a root and the detached peers it spawns) can now carry a shared **group** id, so a whole cohort is recognizable at a glance.
  - New global option `--group <id>` (available on `run` / `serve` / `spawn`) and a new `[runtime] group` config key set the group; the flag overrides the config key, and with neither the agent is ungrouped. A group is a free-form label persisted on the registry entry (`RegistryEntry.group`); registry files written by older versions (no `group` key) still load, and an ungrouped agent's file is byte-unchanged.
  - Detached children **inherit** their launcher's effective group automatically, so the id is named once at the root: `agent-cli spawn` / `/spawn` / the `spawn` tool all propagate it (an explicit `--group`, or the tool's `group` argument, overrides). Because the child resolves `--group` ahead of `[runtime] group`, the inherited value wins even if the child's config names a different default.
  - `agent-cli list` gains a `GROUP` column and a `--group <id>` filter (`agent-cli list --group team` lists only that group's members).
  - New `agent-cli groups` subcommand detects the distinct groups currently running as processes and lists them with member counts (aggregated from the live registry, so a group is reported iff at least one member is alive; ungrouped agents fall under a `-` bucket).
  - Docs updated: `doc/usage.md` (Groups), `doc/architecture.md` (§4, §7.1), `doc/config.md` (`[runtime] group`), `doc/tools.md` (`spawn` tool `group` argument), `README.md`, `README_ja.md`.

## [0.5.0]

### Added

- Project-local configuration — when neither `--config` nor `AGENT_CLI_CONFIG` is set, `agent-cli` now uses a `./.agent-cli/config.toml` under the current working directory if one exists, taking precedence over the default `~/.config/agent-cli/config.toml`. The file is used only when it already exists (never auto-generated), its path is resolved to an absolute path so a detached agent spawned from there reads the same file, and only the current directory is checked (parent directories are not walked). Docs updated: `doc/config.md` §1, `doc/usage.md`, `doc/troubleshooting.md`, `README.md`, `README_ja.md`.

## [0.4.0]

### Added

- Detached agent creation — a running (or one-shot) `agent-cli` can now **create** an `agent-cli` process that does not depend on the parent: it runs headless in its own session, self-registers as a peer, and outlives the launcher.
  - New subcommands: `agent-cli spawn [...]` launches a detached peer (same options as `run`) and returns once it has registered; `agent-cli serve [...]` runs headless (register + serve peers over IPC, no interactive REPL — the target `spawn` launches; usable directly for a foreground headless agent); `agent-cli stop <peer>` requests a graceful shutdown.
  - The detached child is launched with a **double fork + `setsid`**: the intermediate process exits (reaped by the launcher) and the `serve` process is reparented to init, so it survives the launcher's exit, `Ctrl+C`, and terminal hang-up, and never lingers as a zombie. It shares the launcher's config file (hence the same `[runtime] registry_dir`), so it is immediately reachable via `list` / `send` / `ask` / the `send_to` tool.
  - New REPL commands `/spawn [name] [provider]` and `/stop <peer>`.
  - New **opt-in** LLM tool `spawn` (registered as a candidate but not in the default `[tools] enabled`, since autonomous process creation is higher-impact than peer messaging) that lets the model create a detached peer, with an optional fire-and-forget initial prompt.
  - New IPC message `IpcMessage::Shutdown` (acknowledged by the server), used by `stop` / `/stop`, with a `SIGTERM`-by-pid fallback. A headless agent has no console to answer a y/N prompt, so it auto-approves its own tool execution.
  - Docs updated: `doc/usage.md` (Detached agents), `doc/tools.md` (opt-in `spawn` tool), `doc/architecture.md` (§7.1), `README.md`, `README_ja.md`.
- `Tab` completes the slash command being typed in the REPL (`app.rs::command_completion`). A single match completes it and appends a space so an argument can follow (`/sen` → `/send `); several matches extend the line as far as the candidates agree (`/rel` → `/reload-`). Nothing to add, no match, or an argument already started leaves the line untouched. Built-in and custom commands complete alike.

### Changed

- The live command-candidate list is now drawn on the row **above** the prompt instead of below it, so the line being typed stays where the eye already is. The hint row is part of the tracked render block and is cleared with it.

### Fixed

- The `--provider` help text (`agent-cli --help` / `run --help`) now lists all seven backend kinds, including the previously-omitted `claude-code`.

## [0.3.0]

### Added

- New backend `kind = "claude-code"` (`src/ai/claude_code.rs`): drives the locally installed Claude Code CLI (`claude`) as a child process, so `agent-cli` wraps it with its REPL, personas, peer IPC, conversation logging, and custom slash commands. It needs no API key — Claude Code's own authentication is used. Not to be confused with the existing `claude` backend, which is a direct client of the Anthropic Messages API.
  - Two modes. `mode = "delegation"` (default) lets Claude Code run its own tools, apply its own permission mode, and keep its own session; its `tool_use` blocks are deliberately **not** mapped to `ProviderEvent::ToolUse`, because the tool has already run by the time it is reported and converting it would execute every command twice. `mode = "gateway"` passes `--tools ""` and is chat-only: `claude -p` accepts no external tool definitions, so agent-cli's own tools cannot be offered to it either.
  - Two transports. `transport = "stream"` (default) uses `--output-format stream-json --verbose --include-partial-messages` for token-level streaming; `transport = "oneshot"` uses `--output-format json`. Only `delegation` + `stream` + `session = "persistent"` keeps a resident child process; every other combination spawns one child per turn.
  - New `[provider.claude-code]` keys, all optional: `bin`, `model`, `mode`, `transport`, `session`, `tools`, `allowed_tools`, `disallowed_tools`, `permission_mode`, `turn_timeout_secs`, `max_budget_usd`, `system_prompt_mode`, `extra_args`. Unknown values for the enumerated keys are rejected at startup with the accepted set listed.
  - Per-turn timeout kills a stuck child and leaves the provider usable; children are spawned with `kill_on_drop`, so no orphan survives an `agent-cli` exit.
  - `agent-cli providers` and `agent-cli doctor` report the resolved `claude` binary (and its `--version`) instead of an API-key status for this backend.
  - New guide `doc/providers/claude-code.md`; `doc/config.md`, `doc/architecture.md` (§8.1), `README.md`, `README_ja.md`, and `example/config.example.toml` updated.

### Changed

- `README.md` / `README_ja.md`: the highlight stating that agent-cli "does not call out to the `claude` CLI" now says that this holds for the REPL and built-in tools, since driving that CLI is available as the opt-in `claude-code` backend.

### Added

- The `[ui] show_thinking` setting now actually controls thinking display in the REPL (FR-03-1-2 follow-up, T-512). Previously the setting was defined but not consumed by `display_event`. Three values are implemented: `"hidden"` (suppress entirely) / `"collapsed"` (default: truncate each delta to "first 80 chars + first line") / `"expanded"` (full text, previous behavior). Unknown values fall back to `"collapsed"`. Recommended `"hidden"` for long-reasoning models like `glm-5.1:cloud` that fill the screen with thinking output.
- The Ollama parser now emits `message.thinking` fields as `ProviderEvent::Thinking` (FR-03-1-2, T-511). Thinking-capable models like `glm-5.1:cloud` display `[thinking] ...` in the REPL. Emission order is `Thinking` → `Text` → `ToolUse` (consistent with Anthropic convention). `Capabilities::thinking` is now set to `true`.
- Added `[runtime] max_tool_iterations` config key (FR-04-3, T-510/T-510-2). Configurable per-turn tool_use iteration cap. Minimum 1 (`0` and negative values are clamped to `1` internally), maximum `u32::MAX = 4,294,967,295`. See `doc/config.md` section `[runtime]` for configuration method, recommended ranges, and boundary behavior.

### Changed

- Tool-use loop cap changed from 8 (hardcoded) to `[runtime] max_tool_iterations` (default 24) (FR-04-3). The default was raised so that design-then-debug orchestrators (AI generates design artifacts → verification tool → lint fix → final fs_write) fit within a single turn.

### Added

- Initial release skeleton implementation:
  - Standalone Rust CLI (`agent-cli`)
  - REPL + tools + thinking display (Claude Code-equivalent)
  - Four backends: `claude` / `codex` / `ollama` / `llama.cpp`
    - Each backend's stream parser extracted as a pure function, unit-tested with mock input
    - Persona `model` / `temperature` reflected in request body
  - Built-in tools: `shell` / `fs_read` / `fs_write` / `send_to`
  - Inter-agent messaging (Unix domain sockets, JSON Lines)
  - Registry (`<registry_dir>/<agent-id>.{sock,json}`, PID liveness check, stale cleanup)
  - Agent persona files (YAML frontmatter + Markdown body)
    - Resolution order: `--persona` → `[runtime] persona_file` → `<agents_dir>/<name>.md` → built-in default
    - REPL commands: `/persona` / `/reload-persona` / `/peer <id>` / `/tools`
  - Config file `~/.config/agent-cli/config.toml`, individual override via `--config` / `AGENT_CLI_CONFIG`
  - Self-diagnostics `agent-cli doctor`
  - Smoke test `agent-cli selftest` (5 stages)
    - Stage 1: Provider "OK" round-trip
    - Stage 2: Shell tool direct execution
    - Stage 3: IPC round-trip
    - Stage 4: Subprocess startup with registry registration + Ping/Pong + Prompt/Ack
    - Stage 5: Peer prompt to subprocess → AI response → conversation log write confirmation
  - One-liner installer `install.sh`
  - Sample personas: `example/agents/{coder,reviewer,planner}.md`
  - Documentation: `README.md` / `README.en.md` / `doc/` directory / `CONTRIBUTING.md` / `CHANGELOG.md` / `LICENSE`
  - GitHub Actions CI (`.github/workflows/ci.yml`): fmt / clippy / build / test / doc / selftest
  - Input history persistence (`<log_dir>/history.txt`, last 200 entries) and REPL `/history [n]` command
  - `agent-cli list` column-aligned output
  - Semi-automated acceptance test script `scripts/manual_acceptance.sh`
    - Supports mandatory A (claude) / B (ollama) and optional D1 (codex) / D2 (llama.cpp)
    - Auto-determines SKIP based on API key / local server availability

### Verification

- `cargo build` with zero warnings
- `cargo clippy --all-targets -- -D warnings` passes
- `cargo fmt --all -- --check` passes
- `cargo test` all 74 tests pass (Provider parsers, Agent loop E2E, IPC, personas, doc consistency, CLI consistency, Ollama thinking, `max_tool_iterations` boundary values)
- `cargo doc --no-deps` with zero warnings

[Unreleased]: https://github.com/aquaxis/agent-cli/compare/v0.17.0...HEAD
[0.17.0]: https://github.com/aquaxis/agent-cli/compare/v0.16.0...v0.17.0
[0.16.0]: https://github.com/aquaxis/agent-cli/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/aquaxis/agent-cli/compare/v0.14.0...v0.15.0
[0.14.0]: https://github.com/aquaxis/agent-cli/compare/v0.13.0...v0.14.0
[0.13.0]: https://github.com/aquaxis/agent-cli/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/aquaxis/agent-cli/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/aquaxis/agent-cli/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/aquaxis/agent-cli/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/aquaxis/agent-cli/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/aquaxis/agent-cli/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/aquaxis/agent-cli/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/aquaxis/agent-cli/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/aquaxis/agent-cli/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/aquaxis/agent-cli/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/aquaxis/agent-cli/releases/tag/v0.3.0
