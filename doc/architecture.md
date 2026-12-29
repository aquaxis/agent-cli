# Architecture Overview (`architecture.md`)

This is a summary of the design. Read it as a map for implementation.

## 1. Big Picture

```text
+--------------------+        +--------------------+
| agent-cli (proc A) |        | agent-cli (proc B) |
|  - 1 AI agent      |        |  - 1 AI agent      |
|  - REPL front-end  |        |  - REPL front-end  |
|  - Tools registry  |        |  - Tools registry  |
|  - IPC server      |<------>|  - IPC server      |
|  - IPC client      | local  |  - IPC client      |
+----------+---------+  IPC   +----------+---------+
           |                              |
           v                              v
       AI Provider API              AI Provider API

Registry directory:
  $XDG_RUNTIME_DIR/agent-cli/   or /tmp/agent-cli/
    └─ <agent-id>.sock   ... IPC socket for each process
    └─ <agent-id>.json   ... metadata (name/provider/model/persona/...)
```

- 1 process = 1 agent.
- Inter-process communication uses **local Unix domain sockets** (`0600`). No publicly open ports.
- HTTP communication to backends is independent per process.

## 2. Module Structure

```text
src/
├── main.rs                 ... CLI entry point / subcommand dispatch / definitive exit via shell::exit
├── cli.rs                  ... clap argument definitions
├── app/
│   ├── mod.rs              ... `run`, the interactive start: Session / Running / ReplState / connect_tools / run_team
│   ├── session.rs          ... what an interactive and a headless start share: Identity / signals (Termination) / connect_mcp / forwarding of peer messages
│   ├── runners.rs          ... `serve` (run_headless, drain at the end) and `one-shot` (run_oneshot, exit_on_signal)
│   ├── banner.rs           ... the startup logo and the session's data
│   ├── logo.rs             ... the logo's face, layouts, themes and frames
│   ├── logo_anim.rs        ... the logo's animation task (input stays usable)
│   ├── input_loop.rs       ... run_input_loop: raw or line mode / PromptState / RawModeGuard
│   ├── raw_loop.rs         ... the raw-mode loop: run_input_loop_raw / RawLoop, its `select!` arms
│   ├── raw_loop/
│   │   └── events.rs       ... terminal events of the raw loop: keys, wheel, mouse selection
│   ├── line_loop.rs        ... the line loop for piped input and a terminal without raw mode
│   ├── pump.rs             ... the input pump: the one thread that reads the terminal's events
│   ├── keys.rs             ... what a key means: handle_key / approval_verdict
│   ├── history.rs          ... the input history: its file and the lines in memory
│   ├── prompt.rs           ... PromptRenderer: prompt block, cursor and candidate rows / text of an approval request
│   ├── paint.rs            ... drawing the prompt block on the live or the scrolled screen
│   ├── output.rs           ... the print seam: the `raw_*` writers and the `stream_*` pair
│   ├── display.rs          ... the display task: prints the agent's events, drives the indicator / suppression_decision
│   ├── team.rs             ... the interactive main agent: assignment / approvals / notices / status rows
│   ├── record.rs           ... the Team's conversation record, and what it passes on
│   ├── sub_agent.rs        ... `serve --sub-agent`: the sub-agent's side of its link
│   ├── slash.rs            ... slash-command dispatch / Tab completion and suggestions / peer commands
│   ├── slash/
│   │   └── help.rs         ... `/help`, with the lines of the two-level start
│   ├── submit.rs           ... a submitted line: classification / line queue / own-turn numbering / turn progress / cancel order
│   ├── indicator.rs        ... StatusIndicator (spinner + elapsed row) / display_event / tool-line shortening
│   ├── zone.rs             ... the turn zone (scroll region the running turn writes into) / clock-block hit tests
│   └── overlay.rs          ... ScrollOverlay (wheel scrollback on the alternate screen) / pinned bottom block / body slice
├── editor.rs               ... input buffer and history cursor (InputState) / display-width math
├── theme.rs                ... colour palette: Role -> ANSI 16 colour + attributes / paint / ColorMode / Theme
├── scroll.rs               ... session transcript (ring buffer) / SGR-aware wrap / scroll viewport arithmetic
├── select.rs               ... mouse selection of the log: range arithmetic / highlight / text extraction
├── clip.rs                 ... clipboard delivery: OSC 52 (base64, tmux passthrough) or `[ui] copy_command`
├── permissions.rs          ... `[permissions]` rules: parse / match a call's gated argument / Decision
├── swarm.rs                ... how far an agent may go in creating agents: SpawnLimits / spawn_allowance
├── shell.rs                ... `!<command>`: line classification / ShellRun (spawn, stream, timeout, cancel) / context message
├── shell/
│   └── job.rs              ... ToolJob: a tool command with everything it started, and its end
├── custom_commands.rs      ... `.md` custom slash command discovery / `@file` + `$ARGUMENTS` expansion
├── agent.rs                ... the agent task: Agent and the loop over its inputs
├── agent/
│   ├── event.rs            ... AgentInput / AgentEvent / peer_context_text
│   ├── turn.rs             ... process_turn: requests to the provider and the tool calls they lead to / finish_cancelled
│   ├── answer.rs           ... reading one answer of the provider
│   ├── call.rs             ... run_call: one tool call with `[permissions]`, approval, run and result / cancel_tool_results
│   ├── approval.rs         ... ApprovalRequest / Verdict / request_approval
│   ├── cancel.rs           ... CancelToken
│   ├── compaction.rs       ... maybe_compact_history (`[history]`)
│   └── hosted.rs           ... calls that Claude Code or Codex make while their answer goes on
├── commands.rs             ... providers / setup / config / mcp list
├── commands/
│   ├── launch.rs           ... starting other processes: spawn_detached / start_sub_agent
│   ├── peers.rs            ... list / groups / send / ask / stop
│   └── doctor.rs           ... `doctor` and its checks
├── update.rs               ... `update` self-update (GitHub lookup + cargo install)
├── aiprj.rs                ... `--setup-aiprj`: question / download and run of the aiprj installer / notice
├── config.rs               ... Config / what the start adds to it: overrides, the table of the kinds a section serves, paths
├── config/
│   ├── sections.rs         ... the sections of the file with their defaults
│   ├── layers.rs           ... ConfigSource, the chain of files / merge / legacy spellings
│   └── load.rs             ... load / DEFAULT_CONFIG, the generated file / write_default
├── id.rs                   ... AgentId
├── history.rs              ... opt-in history-window mgmt (estimate_tokens/old_span/render_transcript)
├── persona.rs              ... persona (YAML + body)
├── log.rs                  ... conversation log
├── error.rs                ... AppError
├── ai/
│   ├── mod.rs              ... Provider trait, build()
│   ├── claude.rs           ... Anthropic Messages (SSE, thinking, tool_use)
│   ├── claude/
│   │   └── tool_loop.rs    ... the thinking blocks of the running turn, sent back with its tool calls
│   ├── claude_code.rs      ... Claude Code CLI as a child process (stream-json in both directions): the provider, its session
│   ├── claude_code/
│   │   ├── settings.rs     ... `[provider.claude-cli]` and the arguments of `claude`
│   │   ├── child.rs        ... the child: start, stdin, end
│   │   ├── exchange.rs     ... reading a turn, with the calls of agent-cli's tools in it
│   │   └── lines.rs        ... stdout lines -> ProviderEvent
│   ├── hosted.rs           ... agent-cli's own tools for claude-cli / codex-cli: selection, names, wire formats (pure)
│   ├── cli_child.rs        ... what claude-cli and codex-cli share: executable lookup, enum keys, stderr tail, turn clock
│   ├── codex.rs            ... OpenAI Chat Completions (SSE, function calling; keyless capable); the wire of `codex` and of every configured provider with `api = "openai"` (`strata`, `maya`, `coralbricks`, `llama.cpp` among them)
│   ├── codex_code.rs       ... Codex CLI as a child process: the provider
│   ├── codex_code/
│   │   ├── settings.rs     ... `[provider.codex-cli]`: read, checked, transport chosen
│   │   ├── link.rs         ... the resident app-server child and the hold on it
│   │   ├── rpc.rs          ... JSON-RPC messages of the app-server
│   │   ├── turn.rs         ... one turn on the app-server
│   │   ├── exec.rs         ... `codex exec --json` for `items` / `oneshot`
│   │   └── spacing.rs      ... line ends between the messages of a turn
│   ├── pairing.rs          ... tool calls and their results go out in pairs: unmatched halves are left out
│   ├── openai_chat.rs      ... Chat Completions helpers: messages, stream parser (codex and the kinds it serves, opencode cloud, llama.cpp)
│   ├── ollama.rs           ... Ollama /api/chat (NDJSON, tool_calls)
│   ├── opencode.rs         ... OpenCode local session API / Zen cloud (OpenAI- or Anthropic-compatible via `api`)
│   ├── configured.rs       ... the provider a `[provider.<name>]` section describes — one of the user's own, or one of the four kinds with a table of defaults: carries it into the wire's constructor (`api` = "openai" -> `CodexProvider::from_parts_with_source`, "anthropic" -> `ClaudeProvider::from_parts_with_source`)
│   ├── tool_bridge.rs      ... tool definition format conversion
│   └── stream.rs           ... SSE frame assembly
├── tools/
│   ├── mod.rs              ... Tool trait, ToolRegistry
│   ├── bash.rs             ... bash command execution
│   ├── read.rs             ... line-numbered file read
│   ├── write.rs            ... file write
│   ├── edit.rs             ... exact string replacement
│   ├── glob.rs             ... glob pattern file search
│   ├── grep.rs             ... regex content search
│   ├── monitor.rs          ... long-running command monitor
│   ├── spawn.rs            ... detached peer creation (opt-in, not enabled by default; an interactive start never offers it)
│   ├── list_agents.rs      ... the agents this one created (own subtree only)
│   ├── stop_agent.rs       ... stop an agent this one created (own subtree only)
│   ├── websearch.rs        ... web search (config-driven)
│   ├── webfetch.rs         ... URL fetch + HTML-to-text
│   └── send_to.rs          ... peer prompt delivery
├── ipc/
│   ├── mod.rs              ... IpcMessage (Prompt / PromptReply / Ack / Error / Ping / Pong / Context / Shutdown) / TurnOutcome
│   ├── server.rs           ... UnixListener (0600) / Drop performs accept abort + socket deletion / the refusal a sub-agent answers with
│   ├── client.rs           ... UnixStream
│   ├── registry.rs         ... <agent-id>.{sock,json} scan / Drop performs automatic cleanup
│   └── link.rs             ... the sub-agent link: ToSub / ToMain messages over a socket pair as stdin, JSON-lines framing
└── mcp/
    ├── mod.rs              ... MCP client: McpTool, connect_all / attach, probe_all
    ├── client.rs           ... McpClient + McpTransport seam; StdioTransport (subprocess JSON-RPC)
    ├── http.rs             ... HttpTransport: Streamable HTTP (POST + JSON/SSE reply, session id)
    └── proto.rs            ... pure JSON-RPC + tools/list & tools/call & SSE/header shaping (unit-tested)
tests/
├── detached_spawn.rs       ... integration: detached agents, from `spawn` to their end
├── setup.rs                ... integration: `agent-cli setup`, each test with a home directory of its own
├── setup_aiprj.rs          ... integration: `--setup-aiprj` up to the download
├── sub_agent.rs            ... integration: a process in sub-agent mode over a real socket pair
├── selftest/               ... the smoke test, a program of its own: `cargo test --test selftest`
│   ├── main.rs             ... options / the five stages / verdict and exit code
│   ├── program.rs          ... the program under test: effective configuration, temporary directory, `one-shot`
│   ├── peer.rs             ... a child agent: registry entry, messages over its socket, its log
│   └── model.rs            ... the stand-in for the model in stage 2
├── logo/
│   └── fixtures/           ... reference output of the startup logo: plain rows, colours, frames
└── unit/                   ... the unit tests, in a tree that mirrors `src/`
```

Unit tests stand in `tests/unit/`, apart from the program: the tests of `src/<path>.rs` in
`tests/unit/<path>.rs`, those of `src/<dir>/mod.rs` in `tests/unit/<dir>.rs`. The file under
test ends with the line that names them, here `src/app/logo.rs`:

```rust
#[cfg(test)]
#[path = "../../tests/unit/app/logo.rs"]
mod tests;
```

The path is relative to the directory of the file that holds the line. The tests are
modules of the program all the same, so they reach its private items; cargo builds no
target of its own from `tests/unit/`. A few modules have names of their own:
`ai/wire_tests.rs` tests the HTTP backends against a stub server, `ai/diagnostics_tests.rs`
and `config/tests_configured.rs` hold further tests, and `ai/testing.rs`,
`ipc/registry/testing.rs` and `tools/list_agents/tests_support.rs` hold helpers.

`tests/selftest/` is the smoke test. It uses the program from outside only: its commands,
its registry, the JSON lines of its socket and its log. Two of its stages ask the
configured provider, so its target in `Cargo.toml` has `test = false` and `cargo test`
starts it only by name; `cargo clippy --all-targets` leaves it out for the same reason. It
is not installed with agent-cli. See [`doc/usage.md`](usage.md#smoke-test).

`src/` itself contains no test code, with one exception: the recording guard in
`src/scroll.rs` (`OWNER`, `may_record`) is compiled differently under test, where only the
thread that installed the transcript may write to it. Tests run in parallel and share that
one transcript, and only the functions that install and record can hold the guard. Three items
are part of the program although only tests read them, and say why at their place:
`Provider::name`, `Provider::client_debug` and `ScreenGuard::depth`.

Key types:

- `Agent.auto_approve: Arc<AtomicBool>` -- toggled at runtime with `/auto on|off`
- `Agent.approval_tx: Option<mpsc::Sender<ApprovalRequest>>` -- approval request path to the input loop
- `enum PromptState { Ready, Pending, AwaitingApproval(oneshot::Sender<Verdict>), Shell }` -- the state of the input loop; `Shell` occurs only in the raw-mode loop; `ReplState.team: Option<Arc<TeamView>>` says the interactive (raw-mode) start runs the two-level form instead (`app/team.rs`)

## 3. Core Data Flows

### 3.1 User Prompt Processing

```text
stdin -> run_input_loop -> mpsc -> Agent loop -> Provider -> ProviderEvent stream
            ^                          |
            |                          +-- text_delta -> mpsc -> display task -> stdout
            |                          +-- thinking   -> mpsc -> display task -> stdout
            |                          +-- tool_use   -> approval (3.3) -> ToolRegistry -> ToolOutput
            |                          +-- hosted call -> the same, while the stream goes on (8.1)
            |                          +-- Done       -> mpsc -> display task -> agent_idle notification -> input loop
            |
            +-- On receiving agent_idle, transitions Pending -> Ready and redraws the next prompt `> `
```

- `run_input_loop` (`app/input_loop.rs`) keeps `enum PromptState { Ready, Pending, AwaitingApproval(oneshot::Sender<Verdict>), Shell }` and multiplexes 4 channels (shutdown / idle / approval / stdin) via `tokio::select!`. In the two-level start (`ReplState.team` is set) no turn ever runs in this process, so the loop never holds `Pending`: every line is handed to the **Team** (`app/team.rs`), and §3.4 describes where a prompt goes.
- It has two front ends. With a TTY it runs `run_input_loop_raw` (`app/raw_loop.rs`): crossterm raw mode, key events handled by `handle_key` (`app/keys.rs`), edit buffer and history cursor in `editor.rs`, prompt redrawn with the command candidates on the row above it, and `Tab` completion resolved against the same candidate list (`command_completion`). Otherwise (pipe, redirect, tests) it runs `run_input_loop_line` (`app/line_loop.rs`) over `BufReader::lines()`. Both feed the same `AgentInput` channel, so tool use, approval, and custom commands behave identically in either mode.
- Piped input runs the single-agent form described in the rest of this section. After sending user input it transitions to `Pending` and suppresses stdin reads until `Done` is received (via `mpsc::<()>` from `display_task`). This prevents interleaving of streaming output and input echo, and it is also why piped input reaches EOF only after the in-flight turn has finished.
- Input starting with `/` is dispatched by `handle_repl_command`: built-in commands first, then an exact custom-command match, then a unique prefix match (auto-executed and reported as `[auto] /<typed> → /<resolved>`); several matches list the candidates. A resolved custom command is expanded by `custom_commands::expand_template` and entered into the same `AgentInput::UserPrompt` path as a typed prompt.
- When `[history] enabled = true`, `process_turn` calls `maybe_compact_history` **before** the provider call: if estimated tokens (≈ chars/4) exceed `max_context_tokens`, the old span is summarized by a no-tool provider call into one system message. If the rest of the history is over budget by itself, its oversized tool results are cut; a summary that does not fit even then is left out. Best-effort (failure or an incomplete summary → the oldest messages are dropped until it fits, never fails the turn); disabled by default → full history replayed verbatim. See §8 and `doc/config.md` §11.3.
- Tool execution iterates up to `[runtime] max_tool_iterations` (default 24, minimum 1, maximum `u32::MAX`). See `self.config.runtime.max_tool_iterations.max(1)` in `agent/turn.rs::process_turn`. This is a guard mechanism to prevent infinite loops. When `auto_approve_tools=false` (default), y/N confirmation is obtained via the approval channel described in 3.3.
- On reaching the limit: If the AI continues returning `tool_use` after exhausting the configured number of iterations, the loop exits and issues `AgentEvent::Info { message: "max tool-use iterations reached" }` followed by `AgentEvent::Done` in this order. Notification goes through the Info channel rather than the Error channel (since it means "not converged" rather than "abnormal"). The REPL treats it the same as a normal `Done` and redraws the next input prompt. `one-shot` prints it as an error on stderr and exits 1. For meaning, mitigation, and recommended ranges, see `doc/troubleshooting.md` / `doc/config.md`.
- `Done` is always issued not only on normal response completion but also when `provider.complete_stream` fails, ensuring the input loop never gets stuck in Pending state.
- **Cancellation (`Esc` during a turn)**: `Esc` / `Ctrl-C` while `Pending` (and `Esc` at the approval prompt, which also denies the pending tool) cancels every turn the user has submitted so far, then prints `[info] cancelled by user` and flips straight back to `Ready` — the prompt never waits for the agent. The user's turns are numbered from 1 in the order they are submitted; the input loop, the agent and the display task each count the same sequence, and a peer's turn has number 0. `CancelToken` (in `agent/cancel.rs`) holds a mark, "own turns up to n are cancelled", so an `Esc` between submitting a line and its turn starting still counts: such a turn emits `TurnStart` and ends before the provider is asked. `process_turn` also observes the token at the top of each tool iteration, while it waits for the response headers, in a `biased` `tokio::select!` against `stream.next()` (so the response body read is dropped mid-stream), and a `select!` against `tool.invoke()` (a running tool is abandoned; dropping the `ToolJob` of `bash` and `monitor` ends the command, and the turn waits for that). It then calls `finish_cancelled`, which appends `cancel_tool_results` — one `cancelled by user` `ToolResult` per tool call left without one, so the assistant message's `tool_calls` stay balanced and the next request is still valid — and emits `Info` + exactly one `Done`. `display_task` drops every event of an own turn at or below the mark and sends no idle notification for it, so a cancelled turn can neither print over a later one nor release it. A cancelled peer turn has no number; for it a shared `Arc<AtomicUsize>` suppression counter and the pure `suppression_decision(is_terminal, outstanding)` drop the events up to and including its terminal one. `/cancel` raises the same token (useful for a turn started by a peer prompt); the token's plain flag is reset at the start of every turn, so a cancellation raised while idle never leaks forward, and the mark never covers a turn submitted after it.
- **Turn progress indicator**: `process_turn` opens every turn with `AgentEvent::TurnStart`, which prints nothing and exists solely to mark the boundary. `display_task` is a `tokio::select!` over the event channel and a 100 ms `interval`; the tick advances a `StatusIndicator` (in `app/indicator.rs`) that owns the bottom row of the output — a spinner plus the elapsed time since `TurnStart`, redrawn in place under the line describing what is running (`MoveToColumn(0)` + `Clear(FromCursorDown)`, so the erase is exact). The row is cut to `terminal_width - 1` columns so it can never wrap, and while the indicator is enabled (`DisplayState::compact_output`) the neighbouring output is kept short too: `[tool-call]` is cut to one row and `[tool-result]` to `TOOL_RESULT_ROWS` (5) wrapped rows plus a `… +N more lines` marker (`compact_tool_result`), screen-only — the model and the conversation log still get the whole result. It is painted only from column 0 of a fresh row — `event_ends_at_line_start` decides that per event, so a half-written row of streamed text is never disturbed — and it is cleared before any other output is written. On the terminal event it collapses to one permanent `✔ <elapsed>` (`✗` after an error); a cancelled turn's suppressed events call `abandon_run`, leaving no mark. The indicator is shared with the input loop as an `Arc<Mutex<..>>` so the loop can `suspend()` it (can clear the row) before printing `[info] cancelled by user`, the approval prompt, or on shutdown, and `resume()` it when the approval answer returns the REPL to `Pending`; the lock is only ever held across synchronous writes. It is enabled only when stdin and stderr are both TTYs and `[ui] show_progress` is true, and is a complete no-op otherwise (`serve` mode never constructs one).
- **Live `thinking` view**: while the indicator is on (and `[ui] show_thinking` is not `hidden`), `AgentEvent::Thinking` is no longer printed inline — `display_event` skips it and the display task feeds it to the indicator, which buffers the turn's reasoning and renders its tail beneath the spinner. `editor::wrap_display` folds the text to `terminal_width - 3` columns, the last `THINKING_ROWS` (10) rows are shown with a `… +N more` marker, and the whole block is bounded by `terminal_height - 5` so expanding can never push the conversation off the screen. Because the block is now several rows tall, `clear` moves up `painted_rows - 1` before erasing. Clicking it toggles the tail view against the full one. Who owns mouse reporting depends on `[ui] mouse_scroll`: with the wheel scrollback live (the default) the input loop enables reporting for the whole raw-mode session and the indicator's own switch is disabled (`owns_mouse`, see below), so text selection needs Shift throughout; with `mouse_scroll = false` the indicator enables reporting in `start()` and releases it in `finish()` / `abandon_run()`, so Shift is only needed while a turn is actually running. `RawModeGuard`'s `Drop` disables it either way, as a safety net. The input loop reads `CtEvent::Mouse`, resolves the block's rows with one cursor query routed through the pump (see below) — the display task is the last writer during a turn, so the cursor stands on the block's final row — and tests the click with the pure `click_hits_indicator`.
- **Input pump (v0.25.0)**: crossterm funnels every `event::poll`/`read` through one global reader whose timed `poll` gives up on a lock miss and whose `read()` blocks without a timeout. A `spawn_blocking` poll task per loop iteration, the drain on the loop thread, and a synchronous `cursor::position()` on the same thread made several consumers race against one reader: under heavy output the delivered keystrokes lagged at the poll-timeout beat and could stop arriving entirely when a blocking read parked behind another consumer's, and the shared parser desynchronized enough for mouse-report fragments to surface as typed text. `run_input_pump` (`app/pump.rs`) owns every reader call on one named thread (`input-pump`): it polls, drains everything available (the former per-iteration drain's batch discipline), forwards events to the loop over a bounded channel, and answers cursor-position queries from the same thread (the loop-side query channel is bounded by `PUMP_QUERY_TIMEOUT`, whose expiry falls back to the same `Err` handling a direct error had). The loop receives instead of polling, coalescing queued events with `try_recv` so a wheel burst repaints once; the handling body, its ordering guarantees and all its pure-function test seams are unchanged.
- **Colour scheme**: `theme.rs` holds the whole palette as a mapping from a `Role` (what a piece of text *is* — `PromptSymbol`, `ToolName`, `ToolArgs`, `Progress`, `Success`, `Confirm`, …) to an ANSI 16 foreground colour and its attributes, plus the pure `paint(role, text)` that wraps a string in the SGR sequence and closes it with a reset. `ColorMode { Auto, Always, Never }` comes from `[ui] color`, and the pure `resolve(mode, is_tty, NO_COLOR, TERM)` is evaluated **once per stream at startup** into a `Copy` `Theme { stdout, stderr }`, which is carried on `ReplState`, `DisplayState` and `StatusIndicator`. `Theme::out` / `Theme::err` return `Cow::Borrowed` unchanged when that stream has no colour, so a plain session is byte-identical to an uncoloured build and `run_headless` simply uses `Theme::plain()`. Two invariants make it safe next to the display maths: **paint last** — `str_display_width`, `truncate_display` and `wrap_display` (in `editor.rs`) count every character, so styling is applied only after a line has been measured, cut and wrapped, and `PromptRenderer` keeps computing its cursor column from the *plain* prompt and buffer — and **one sequence per row**: multi-row output (`style_rows`, the indicator's block) is styled row by row, so a colour never spans a line break that may later be erased and redrawn. The `[tool-call]` line is the one composite: `style_tool_call_line` splits the finished line on its second space, colouring `[tool-call] <name>` and the arguments separately. Answer text (`AgentEvent::Text`) is deliberately never styled.
- **Reported results (`IpcMessage::Context`)**: a peer message can be delivered as a *report* instead of a prompt. `Prompt` makes the receiver run `process_turn` — with no `reply_to` that is a provider call whose answer has no recipient, so N children reporting in cost the parent N wasted turns. `Context { from, from_name, text }` (the same field names `Prompt` uses) is mapped by the IPC readers in **both** loops — `run` and `run_headless`, since a child may have children of its own — onto the `AgentInput::Context` the `!` shell path already uses: the agent appends one `Message::User`, writes `LogEvent::PeerContext`, and does nothing else. The text is built by the pure `agent::peer_context_text`, which gives it the same `[peer report from <name> (<id>)]` header shape a peer prompt has, so a model receiving several can tell them apart. The only event emitted is one `AgentEvent::Info` naming the sender and the size — a result that produced nothing on screen would be indistinguishable from a lost one, while printing several thousand-character reports would bury the session. No `TurnStart`, no `Done`, no idle notification, so the progress indicator never starts and the REPL is never released from anything. `send_to` chooses with `delivery` (`"prompt"` | `"report"` | `"ask"`, resolved ahead of the deprecated `wait_reply` alias). Adding a variant leaves the other seven messages' encoding untouched; an agent-cli that predates it answers `Error { "parse error: unknown variant ..." }` and stays up, which the tool uses as the signal to resend the text as a prompt and say so, rather than failing the sender's turn. Arrivals during a running turn are never lost: the IPC readers run alongside every turn and push both kinds onto the same serial input queue. `process_turn` takes the reports that have arrived out of the queue before each further request, when every tool call has its result; one behind a waiting `/clear` stays, and what comes later is appended after the turn. In the two-level start the reports go to the main agent, which passes them on with the next prompt. A queued peer prompt survives a cancellation and still runs after it (the wedge and exit-when-idle tests pin both), and a prompt arriving right behind a report opens its forced turn with the report already in the conversation — the doorbell a child sends (`delivery="prompt"` right after its report; `doc/tools.md`) when the parent must act at once.
- **Agent trees (`spawn` / `list_agents` / `stop_agent`)**: a peer's `RegistryEntry` carries `ancestors` — the chain of agents that created it, root first — so `parent()` is its last element and `depth()` its length. The whole chain is kept rather than just the parent because an agent in the middle can exit: `list_entries` prunes its file, and its children would otherwise become unattributable. `descendants_of` is therefore a filter (`is_descendant_of` / `distance_from`) rather than a walk, and orphaned grandchildren stay in the tree that created them. The chain reaches a new peer through the environment — `spawn_detached` sets `AGENT_CLI_ANCESTORS` on the child's command, never on its argument vector, so every existing subcommand's behaviour is untouched — and the child reads it once at startup (`ancestors_from_env`) and writes it into the entry it registers. The field is `#[serde(default, skip_serializing_if = "Vec::is_empty")]`, so registry files written before it existed load as roots and an agent a human started serialises exactly as it always did. `swarm.rs` holds the policy as one pure function, `spawn_allowance(live_children, depth, limits)`: `[spawn] max_children` (live direct children, counted from the registry at call time, so an exited child has already freed its slot) and `max_depth`, with depth answered first because no amount of stopping children changes it. It is called by the **`spawn` tool** before anything is created — `agent-cli spawn` and `/spawn` are deliberately unbounded — and a refusal is a `ToolOutput::err` naming the limit, its value and the count. `stop_agent` resolves the target like `agent-cli stop` does, then requires it to be in the caller's subtree (`stop_permission`, pure) before delegating to `commands::request_stop`, which `agent-cli stop` uses too, so there is one implementation of stopping and an agent can only undo what it did.
- **Lines submitted during a turn (`app/submit.rs`)**: `classify_submission` sorts a line into run-now (built-ins, `!`, anything that only prints), queue (prompts, custom commands, `/clear`, `/reset`, `/reload-persona`) or cancel. Queued lines wait in a `LineQueue` local to the input loop; when the prompt becomes `Ready` the loop submits from it, through the same path as a typed line, until a turn starts or it is empty. A turn a peer started holds the queue too. Work that waits for another process (`/send`, `/spawn`, `/stop`) runs in a `JoinSet` whose reports the loop prints, so the loop never blocks. A `!` command may run beside a turn; if the turn ends first the state becomes `Shell` until the command ends.
- **`/background`**: nothing is moved. With raw mode every prompt already runs in a sub-agent, and the line loop reads no line during a turn; the command only says so.
- **End of a turn on screen**: while the turn zone is armed the writers only record, and a 100 ms beat paints. `zone_disarm` therefore repaints the whole region from the record; it must not go by what earlier beats painted, because a turn can end before the first of them.
- **`!` shell commands**: a submitted prompt line is classified by the pure `shell::classify_line(line, enabled)` into `Command` (`/…`), `Shell` (`!…`), `ShellUsage`, `Prompt` or `Empty`. That call happens **only inside the two input loops**, on a line the user typed; a peer's prompt is wrapped as `AgentInput::PeerPrompt` by the IPC reader and never passes through it, so no remote agent — and nothing the model produced — can reach command execution. There is no approval gate either: the gate exists because a tool call is the *model's* decision, and a typed `!` is the user's (the model's own shell access is still the `bash` tool). `shell::ShellRun` spawns `bash -lc <command>` with stdout and stderr piped and **stdin closed**, in its own process group, and forwards each line on a channel; the raw loop drives it from a `select!` arm, so output streams through the ordinary `raw_*` writers (wrapped, coloured, in the scrollback transcript) while keys keep being polled — which is what lets `Esc` cancel and `[shell] timeout_ms` fire. Cancelling signals the whole process group, since `bash -lc` forks for the command it was given; the same happens on shutdown, so a command is stopped rather than orphaned. The terminal is never handed over: raw mode stays on and `Ctrl-C` stays a key rather than a signal that would trigger the REPL's own shutdown, which is also why interactive and full-screen programs are out of scope. When the command ends, `shell::context_message` renders the command, its status and the output (capped by `[shell] max_output_kb`, keeping the tail) and the loop sends it as **`AgentInput::Context`** — the one input that appends a `Message::User` to the conversation and does nothing else: no provider request, no `AgentEvent`, no turn. The conversation log records it as `LogEvent::Shell`.
- **Mouse-wheel scrollback**: `scroll.rs` keeps a `Transcript` — a `VecDeque` of the lines the REPL has printed, bounded by `[ui] scrollback_lines` and holding them exactly as they went to the terminal, styling included. It is fed at the one seam every REPL message already passes through: the four `raw_*` writers in `app/output.rs` tee into it before the CR+LF rewriting (`record` leaves a line open when a chunk has no trailing newline, so streamed answer fragments form one line), joined by `PromptRenderer::finish_line` (the echo of a submitted line) and `StatusIndicator::finish` (the `✔ <elapsed>` row). What is erased is deliberately **not** recorded: the indicator's repainted block and the prompt block being edited. The buffer is a process-wide handle installed only by the interactive REPL — the writers are free functions called from several tasks — so the piped loop and `run_headless` keep nothing and pay nothing. Everything else in the module is pure and unit-tested without a terminal: `wrap_styled` (SGR-aware wrapping — a sequence costs no column, is never split, and every produced row re-opens the style and closes with a reset), `marked_rows` / `max_offset` / `body_rows` (the viewport arithmetic, wrapping from the end so a screenful costs a screenful however long the session, each row carrying whether it continues the line above it), and `ScrollView` (the offset, its clamping, and whether a wheel notch changed anything). In `app/overlay.rs`, `ScrollOverlay` turns that into a screen: the first wheel-up suspends the indicator, clears the prompt block and switches to the **alternate screen**, each draw paints the transcript slice row by row with the prompt block pinned beneath it (through `PromptRenderer`, so the cursor arithmetic has one implementation) or, while a turn runs, the indicator's spinner row, and returning to offset 0 — or `Esc`, `Enter`, or leaving the REPL — switches back, which restores the main screen and the terminal's own scrollback untouched. Mouse reporting has to be on at the prompt as well, so when the feature is live the input loop owns it for the whole raw-mode session and `StatusIndicator::set_mouse_capture` is disabled (`owns_mouse`); `RawModeGuard::drop` still turns it off exactly once. Keys keep their meaning: only `Esc` is consumed by the scrolled view (so the first press returns to the live one and a second cancels), and `↑` / `↓` remain history navigation.

- **Permission rules**: `permissions.rs` is the second gate on a tool call, and the finer one — the first (`ToolRegistry::build`, `[tools] enabled` ∩ persona lists) decides which tools exist at all, once, at startup. It reads no file, except that `decide_call` looks up an agent in the registry: `parse_rule` turns `tool` / `tool(pattern)` into a canonical tool name plus one of four `Pattern`s (`Any`, a `Command` for bash/monitor — leading words, a glob over the whole command, or either —, a URL `Domain`, or a `Glob` over `globset`), `subject_of` names the single argument each tool is gated on (`command` for bash/monitor, `file_path` for read/write/edit, `path` — never the *search* `pattern` — for glob/grep, the host of `url` for webfetch, `peer` for send_to, `agent` for stop_agent, and `None` for the rest), and `Ruleset::decide` scans deny, then allow, then `default_mode`. A rule has to read an argument as the tool reads it; where the two could differ, a deny matches more spellings and an allow fewer. Path subjects are matched both as written and as a lexically resolved absolute path, for a deny also against the pattern made absolute (and, for glob/grep, with the directory counted among its own contents), so `read(.env*)` is defeated neither by `./.env` nor by the full path; an allow ignores the written form of a path with `..` or a variable. Resolution is lexical rather than `canonicalize` because `write` and `edit` create files, so symbolic links are not followed. In a command only the path of the program is treated in this way (`matches_command`); what follows it is compared as text. A deny with a pattern also matches a subject that is missing or not a text. `decide_call` adds the lookup by which a deny for `send_to` or `stop_agent` holds for an agent's name and its id. The one impure edge is in `agent/call.rs`, which first refuses arguments that are not a JSON object; the decision sits immediately **before** the `auto_approve` check in the tool loop: a `Deny` refuses without consulting `auto_approve` at all — which is what makes the rules usable for `run_headless`, whose agent auto-approves unconditionally — an `Allow` skips the prompt, and `Ask`, which an unconfigured section always returns, falls through to the pre-existing approval flow untouched. Rules are compiled once at startup and shared with `ReplState` so `/permissions` shows exactly what the agent is deciding with; anything the configuration said that could not be honoured (an unknown tool name, a `*` in the tool name, a pattern on a tool with no gated argument, a `webfetch` rule that names more than a host or a scheme, a `~` inside braces, an unparseable rule, a `default_mode` agent-cli has no equivalent for) becomes a warning printed at startup rather than a silent no-op.

- **Layered configuration**: `ConfigSource` carries an ordered chain of files rather than one path — `~/.config/agent-cli/config.toml` as the base and `./.agent-cli/config.toml` as the overlay, or the files given by a repeatable `--config`, which replaces the chain entirely. `config::merge` combines them as `toml::Value` *before* `Config` is deserialized, so every section is layered without its own merge code: tables merge recursively, scalars and arrays are replaced, and `permissions.deny` / `permissions.allow` union — the one exception, because otherwise a project file could delete a machine-wide deny rule by redefining the list. `DEFAULT_CONFIG` is generated only when no layer exists at all, so a project file never conjures a user-level one; `agent-cli setup` writes it on request, whatever else exists. Both use `write_default`, which never replaces a file and lets it appear complete, or, where the file system has neither hard links nor a rename that replaces nothing, creates it in place. `spawn_detached` passes **every** layer to the child, one `--config` each: handing it only the top layer would drop the base and with it any machine-wide `deny`, leaving a detached agent running under weaker rules than its parent with nothing on screen to say so.

- **Mouse selection of the log**: because reporting is on for the whole session, a drag never reaches the terminal — so `select.rs` provides the one agent-cli makes itself. It is pure: a `Selection` is two `Point`s in viewport coordinates, `row_span` says which columns of a given row the range covers, `highlight` re-emits a styled row with that span in reverse video while preserving the row's own SGR state, and `selected_text` reduces the covered rows to plain text, dropping every SGR sequence and **undoing the wrap** (a row that continues the line above it is concatenated rather than newline-joined), so a line pastes as the line it was. `app/raw_loop/events.rs` owns only the gesture and the screen: `Down(Left)` on the body begins a drag — entering the alternate screen even at offset 0, since the live screen cannot be repainted with a highlight on it — `Drag` extends it and sets the same dirty flag a wheel burst uses (one repaint per drain), `Up` extracts the text and hands it to `clip.rs`. The selection lives on `ScrollOverlay` beside the view offset, which is what lets `draw_scroll_overlay` paint it without a signature change, and it is dropped when the view moves, since a range made at one offset does not describe the rows at another. `body_slice_at` produces the padded slice both the drawing and the copy read, so the highlight and the clipboard can never disagree about which row is which. `clip.rs` delivers: OSC 52 by default (a ~20-line base64, wrapped in tmux's passthrough when `TMUX` is set) so the text lands on the clipboard of whoever is looking at the session — over SSH included — or piped to `[ui] copy_command` when one is configured. OSC 52 is fire-and-forget, so an over-sized selection is refused with its limit named rather than truncated into a silent half-copy, and the reported line says which route was used.
- At startup, `display_task` resolves `ShowThinkingMode { Hidden, Collapsed, Expanded }` from `config.ui.show_thinking_mode()` and branches `AgentEvent::Thinking` rendering across 3 modes. `Hidden` skips rendering, `Collapsed` truncates to "first 80 chars + line 1" via `collapse_thinking_text()`, and `Expanded` shows full text. Setting changes take effect on restart; there is no runtime toggle.

### 3.2 Inter-Peer Messaging

```text
proc A                                          proc B
------                                          ------
/send bob "hi" or send_to tool
   │
   ▼
ipc::client::send (UnixStream)
   │ JSONL: {"kind":"prompt","from":"<A id>","text":"hi"}
   ▼
                                          UnixListener
                                              │
                                              ▼
                                        IpcMessage::Prompt
                                              │
                                              ▼ mpsc
                                       AgentInput::PeerPrompt
                                              │
                                              ▼
                                       Agent loop (B)
                                              │
                                              ▼
                                      Provider response -> screen display
```

**Reply path.** `IpcMessage::Prompt` carries an optional `reply_to` socket path.
When it is set, agent B sends
`IpcMessage::PromptReply { from, text, outcome, cut_off }`
to that socket once its response is complete, instead of only acknowledging
receipt. `outcome` (added with the two-level start, absent from older senders)
is a `TurnOutcome` — `answered`, `failed { message }` or `cancelled` — and
names how the turn ended; `text` is empty for a failed or cancelled turn unless
a partial answer is there. `cut_off` (left out when empty) lists the notices of
answers that were cut off while the turn went on: `ask` prints them on stderr,
`send_to` puts them before the text.

```text
proc A                                          proc B
------                                          ------
agent-cli ask bob "..."  /  send_to { wait_reply: true }
   │ binds a temporary reply socket
   ▼
{"kind":"prompt", ..., "reply_to":"<tmp>/reply.sock"}   ──►  Ack
                                                             │
                                              Agent loop (B) ┘
                                                             │
   temporary UnixListener  ◄── {"kind":"prompt_reply","text":"..."} ─┘
   │
   ▼ prints the response text (ask) or returns it as tool output (send_to)
```

Two callers use it: the `ask` subcommand (`commands/peers.rs::ask_and_receive`, default
timeout 120 s, `--timeout` to change) and the `send_to` tool with
`wait_reply` / `delivery="ask"`. With `reply_to` absent the flow is
fire-and-forget, which is what `/send` and `agent-cli send` use. A reply whose
outcome is `failed` or `cancelled` is an error for both: the reason travels in
`text`, and `ask` exits non-zero while the tool returns it as the result. A
receiver's refusal (`Error`, a message the peer did not accept) is an error the
same way.

### 3.3 Tool Execution Approval I/O Integration

Approval is handled via a two-channel path between the agent task and the input loop (direct reads from `std::io::stdin` are prohibited).

```text
Agent::process_turn (auto_approve=false)
   │
   ├── ApprovalRequest { asker, tool_name, args, response: oneshot::Sender<Verdict> }
   │       │
   │       ▼ mpsc::Sender<ApprovalRequest>
   │   run_input_loop  (transitions to PromptState::AwaitingApproval(resp_tx))
   │       │
   │       │ Draws "[tool approval] ... approve? [y/N]:"
   │       │
   │       ▼ reads the next line from stdin
   │   y/yes -> resp_tx.send(Verdict::Yes), otherwise -> Verdict::No
   │       │
   │       ▼ oneshot::Receiver<Verdict>
   └── based on approval result, executes tool or "user denied tool execution"
```

- `auto_approve` is shared between the agent and REPL via `Arc<AtomicBool>` and can be toggled at runtime with the REPL command `/auto on|off|status`.
- While awaiting approval (`AwaitingApproval`), if a shutdown signal arrives, `resp_tx.send(Verdict::No)` provides a fail-safe default, and the agent's `oneshot::Receiver::await` resolves immediately, preventing any dangling waits.
- In the two-level start a sub-agent's request reaches the loop as the same `ApprovalRequest`, with an `asker` naming the sub-agent; the `Verdict` it is answered with distinguishes `Yes` from `Esc`'s `Cancel`, which cancels the asking sub-agent's prompt (§3.4).
- In the two-level start §3.4 takes this place: a sub-agent asks, and the request is labelled `asker: Some(<sub-agent name>)`. The answer is the same `Verdict` (`Yes` / `No` / `Cancel`) as in a single-agent loop, where everything but `Yes` counts as no.

### 3.4 The sub-agent link (the two-level interactive start)

Started on a terminal, `app::run` replaces the single **Agent task** with a
**Team task** (`app/team.rs`) that reads the same `AgentInput` channel. The Team
makes no model call and connects no MCP server: it assigns every prompt to a
sub-agent and reports the answer. The sub-agent is `agent-cli serve --sub-agent`,
launched like any detached agent (`commands/launch.rs::start_sub_agent`, `launch`), but
its **stdin is one end of a socket pair**.

The link (`ipc/link.rs`) is JSON Lines over that socket pair, one end per
process, and not another `IpcMessage` on the registry sockets: those accept any
process of the same user and verify no sender id — cancelling a prompt and
answering an approval must belong to the two ends alone. Both ends also see,
however the other process died (a crash, `SIGKILL`, terminal hang-up included),
that the connection is over. The message kinds:

```text
main → sub  Run { job, text }        One at a time; the next only after Done.
            Cancel { job }
            Answer { request, approved }
sub → main  Hello { protocol, id, pid, model }   First message, after registration.
            StartFailed { message }  Instead of Hello; the process then exits.
            Ask { request, job, tool, args }     A tool call no deny rule refused.
            CutOff { message }       An answer was cut off; the job goes on with its calls.
            Done { job, outcome, text }          The last message of a job.
outcome     Answered | Failed { message } | Cancelled
```

- `PromptReply` of the registry protocol gets an optional `outcome` along with
  its text (old senders leave it out and an old receiver reads nothing, which
  counts as answered). The Team's `reply` fills it from the outcome, and
  `TurnOutcome::reply_text` keeps `text` readable for those receivers.
- The sub-agent's side is `app/sub_agent.rs` (`run_sub_agent`): the connection
  is moved off fd 0 and `/dev/null` is put there before any child can exist, so
  a command `bash` passes stdin to can neither read the link nor forge a `Done`.
  The agent asks over it about every tool call its own deny rules do not
  refuse, and the end of the link means no to open approvals, cancels and ends
  the process.
- The Team's side holds one `Sub` per member with a `LinkState`; an idle one is
  reused (the one that answered last), a new one is started only below
  `[spawn] max_children` (0 acts as 1), and one let go is watched until its
  process is gone.
- Time limits: launch until `Hello` 10 s; a cancel until `Done` 10 s, then the
  process is ended — `SIGTERM`, and after a short window `SIGKILL`, because the
  tool that blocked the cancel may still be changing things.
- `PROTOCOL` is checked at `Hello`. An older binary rejects `--sub-agent` and
  exits, which the main agent sees as the link closing before `Hello`.
- While there are status rows, the input loop's 150 ms tick (`ZONE_RECONCILE_MS`)
  redraws them with the spinner's next frame, at the prompt and on the scrolled
  screen, but this beat reads the registry only about once a second
  (`PEER_READING_AGE`) and composes the rows from the last reading in between,
  and each repaint goes to the terminal as one synchronized-update frame
  (`put_frame`).

## 4. Registry Specification

`<registry_dir>/<agent-id>.json`:

```json
{
  "id":"agent-01HX...",
  "name":"alice",
  "group":"team",
  "pid":12345,
  "started_at":"2026-05-01T10:00:00Z",
  "provider":"claude",
  "model":"claude-opus-5-5",
  "socket":"/tmp/agent-cli/agent-01HX....sock",
  "persona": {"role":"...","skills":[...],"description":"...","source_path":"..."}
}
```

`group` is optional: it is a label shared by agents launched together (a cohort),
resolved at launch from `--group` / `[runtime] group` and inherited by detached
children (see §7.1). The key is omitted for ungrouped agents, and a registry file
written before the group feature (no `group` key) still loads. A group lives
*inside* an entry — the `registry_dir` remains the sole discovery boundary; a
group is not a separate directory or socket.

During scanning:

- Reads `*.json` and verifies the corresponding `*.sock` exists
- Confirms PID liveness via `/proc/<pid>` existence
- If either is missing, treats as stale and cleans up `<agent-id>.{sock,json}`

`agent-cli list [--group <id>]` renders these entries (with a `GROUP` column and
an optional filter), and `agent-cli groups` aggregates the live entries by group
— since scanning already reaps dead pids, a group is reported as running iff at
least one member is alive.

## 5. Provider Abstraction

```rust
#[async_trait]
trait Provider {
    fn name(&self) -> &str;       // "claude" | "claude-cli" | "codex" | "codex-cli" | "strata" | "maya" | "coralbricks" | "ollama" | "opencode" | "llama.cpp", or the name of a [provider.<name>] section (a configured provider, the four kinds on the table of defaults among them)
    fn capabilities(&self) -> Capabilities;
    fn model(&self) -> &str;
    fn turn_can_move(&self) -> bool;      // default: false; whether a request can be dropped halfway
    async fn reset_conversation(&self);   // default: does nothing (§8.1)
    fn begin_turn(&self);                 // default: does nothing; the requests until the next call are one turn
    async fn complete_stream(&self, messages: &[Message], tools: &[ToolSpec])
        -> Result<EventStream<'_>>;
}

enum ProviderEvent {
    Thinking { text: String },
    Text     { delta: String },
    ToolUse  { id: String, name: String, args: Value },
    UnreadableCall { id: String, name: String, error: String },  // arguments that are not JSON: answered with an error, not run
    HostedCall { name: String, args: Value, reply: oneshot::Sender<HostedResult> },  // §8.1
    CutOff   { message: String },          // the answer ended at a limit; the calls yielded are complete
    Done,
    Error    { message: String },
}
```

Each backend normalizes its internal representation into the same `ProviderEvent` sequence before passing it upstream.

**A configured provider** — a `[provider.<name>]` section of the user's own, or one of the four kinds on the table of built-in defaults (`strata`, `maya`, `coralbricks`, `llama.cpp`) — is built by `ai::build`, which asks `Config::resolve_kind` for the selected name. The name resolves to `ai/configured.rs`, which hands the section's keys — `model`, `base_url`, `api_key_env`, `temperature` and, on the Chat Completions wire, the sampling keys (`max_tokens`, `top_k`, `top_p`, `min_p`, `repeat_penalty`, `repeat_last_n`, `seed`) — to `CodexProvider::from_parts_with_source` (`api = "openai"`, the Chat Completions wire) or `ClaudeProvider::from_parts_with_source` (`api = "anthropic"`, the Messages wire) under the name of the section, so the two existing wires serve it and no third wire exists. `config::ConfiguredProvider::from_section` holds the rules of the section (`model` and `base_url` required for one of the user's own, `api` one of the two words); the four kinds' defaults — wire, model, address, key variable, and llama.cpp's rule for the address — are laid over what its section leaves unset from the one table `BUILT_IN_DEFAULTS` in `src/config.rs`, which `apply_codex_wire_defaults` / `codex_wire_entry` also serve to `commands.rs` (the `providers` listing) and `commands/doctor.rs`. For `llama.cpp` a `base_url` without a path is given `/v1`, and one with a path is kept as it is, so an address ending in `/v1` is not doubled; requests go to `/chat/completions` below it.

## 6. Persona Mechanism

Priority order:

```text
1. --persona <path>
2. [runtime] persona_file
3. <agents_dir>/<name>.md
4. ./.agent-cli/persona.md (project-local)
5. Built-in default (general-purpose assistant)
```

The persona's `role` / `skills` / body text are synthesized into the system prompt. `allowed_tools` / `denied_tools` are reflected in `ToolRegistry::build`, and the result can be confirmed with `/tools`. `model` / `temperature` override the corresponding provider's request body at startup. Reload is done via the REPL command `/reload-persona` (preserves conversation history). In the interactive start the sub-agents end and new ones take over the whole file, tools, model and temperature included; with piped input only the system prompt changes.

For configuration methods, frontmatter keys, writing examples, and operational scenarios, see [`doc/personas.md`](personas.md).

## 7. Shutdown Coordination

Regardless of the trigger -- `/quit` / `/exit` / `Ctrl+D` (EOF) / `Ctrl+C` (SIGINT) / `SIGTERM` / `SIGHUP` -- all paths converge to the same shutdown sequence.

```text
[/quit /exit handler]   [stdin EOF detected]   [SIGINT/SIGTERM/SIGHUP handler]
              \              |              /
               \             v             /
                +-- shutdown_tx.send(true) (tokio::sync::watch) --+
                                    │
                                    ▼
        ┌─────────────────────────────────────┐
        │ stdin_task.abort()                  │
        │ ipc_task.abort()                    │
        │ signal_task.abort()                 │
        │ drop(input_tx)                      │
        │ agent_handle (500ms timeout)        │
        │ display_task.await                  │
        │ drop(ipc_server)  -> IpcServer::Drop│
        │   - accept loop abort               │
        │   - <id>.sock deletion               │
        │ registry_handle (RegistryHandle::Drop)│
        │   - <id>.sock / <id>.json deletion  │
        └─────────────────────────────────────┘
                                    │
                                    ▼
                          std::process::exit(0)
```

- `IpcServer` and `RegistryHandle` perform abort + file deletion in their `Drop` implementations, ensuring no remnants remain even on panic.
- `main` explicitly exits through `shell::exit`, with 0, with 1 after an error, or with 141 if nobody reads the output any more (`println!` then panics; `main` catches that and says nothing). `shell::exit` first waits for commands that are being ended, to avoid the tokio runtime drop waiting for the `tokio::io::stdin()` blocking thread.
- On development machines, all 5 paths confirmed normal termination within 1 second with no registry remnants (`/quit` 110ms / `/exit` 110ms / `Ctrl+D` 110ms / `SIGINT` 19ms / `SIGTERM` 3ms).
- When awaiting approval (`AwaitingApproval`), on input loop break, `oneshot::Sender::send(Verdict::No)` provides a fail-safe default (see 3.3).
- Signals are handled before the socket is bound, and connecting the MCP servers is raced against the shutdown. A start can therefore be ended by a signal or `agent-cli stop` while it connects: the servers started so far are ended, prompts that came meanwhile are answered as cancelled, and the exit code is 0. `SIGHUP` is left alone where it is ignored at the start, as under `nohup`.
- `one-shot` removes its registry entry, cancels its turn, ends the processes of its provider and MCP servers and exits with 130 (`SIGINT`), 143 (`SIGTERM`) or 129 (`SIGHUP`). If its answer cannot be written it does the same, and exits with 141 without a message for a closed pipe, or with 1 and an error. If its agent task panics, it prints an error and exits 1.
- A command `bash` or `monitor` runs is ended too, whatever the start, and the exit waits for that, about a second at most.

### 7.1 Detached agents (`spawn` / `serve` / `stop`)

`app::run` is the interactive front end; `app::run_headless` is its
non-interactive sibling. `run_headless` builds the same provider / IPC server /
registry / agent / display stack but omits the stdin input loop — a detached
process has `stdin` at `/dev/null`, and `run` treats stdin EOF as shutdown, which
would kill it. Having no console to answer tool approval, `serve` forces
`auto_approve = true` and builds the agent with `approval_tx: None`.

```text
 parent (interactive `run`, or one-shot `spawn`)
   │ commands::spawn_detached()
   │   current_exe()  --config <same>  serve  [--name…]  [--group <launcher group>]
   │   pre_exec(setsid) + stdin/out/err = /dev/null + drop child (no wait, no kill_on_drop)
   ▼
 child (`serve` → app::run_headless): self-registers in the SHARED registry_dir,
   serves peers over IPC, shuts down on SIGINT | SIGTERM | SIGHUP | IpcMessage::Shutdown
```

The launcher passes its own effective group to the child as `--group`, so a
spawned cohort shares one group (§4). Because the child resolves `--group` ahead
of `[runtime] group`, the inherited value wins even if the child's config names a
different default; an explicit group on the `spawn` call overrides the inherited
one.

Independence follows from three facts: `setsid` isolates the child from the
parent's terminal signals; stdio is detached; and the parent never holds the
child with `kill_on_drop` nor `wait()`s on it, so dropping the handle leaves it
running (a spawned agent-cli already has no lifetime tie to its launcher). `stop`
resolves the peer and sends `IpcMessage::Shutdown` (the receiver Acks receipt
and converges on the §7 shutdown), falling back to `SIGTERM` by the registered pid.

A sub-agent is the same `serve` form with a hidden `--sub-agent` flag (§3.4).
It takes prompts only over its stdin link, refuses a peer's `Prompt` / `Context`
on its registry socket with `error: this agent works for <main id>; send to that
agent`, and does **not** build the auto-approving agent: its `serve` stack starts
in ask mode and the link carries its questions to the main agent.

Unlike `run`, `run_headless` shuts down through a **graceful drain**, because a
headless agent is the one being talked to while it goes away. When the shutdown
begins the server rejects new `Prompt` / `Context` deliveries with
`error: agent is stopping; message not accepted` (so a sender learns the truth
immediately instead of having a delivery silently destroyed), the in-flight
turn is cancelled through the cancel path so it closes with
`finish_cancelled` instead of being dropped mid-stream, everything still
queued in the input channel is answered with a truthful `PromptReply`
(`message not processed: the agent was cancelled`; the interrupted turn says
`turn was cancelled; no answer was produced`), and the abort remains only as
a safety net behind a 10 s drain window. `stop` polls the registry until the
entry is gone and reports `stopped: <id> (<peer>)` — or `stop queued: <id>
(<peer>) still draining` after its 6 s poll window — so the reported state is the exit,
not the receipt.

## 8. Context-efficiency Features (opt-in)

agent-cli replays full history to the provider on every send (the provider
APIs are stateless; only the pooled TCP/TLS socket persists). The child-process
backends of §8.1 are the exception: where the program keeps the session, only new
messages are sent. Three opt-in,
default-OFF features reduce cost/latency without changing the per-send model.
Full reference: [`doc/config.md`](config.md) §11.

| Feature | Config | Where | Effect |
|---------|--------|-------|--------|
| Claude prompt caching | `[provider.claude] prompt_cache` | `ai/claude.rs::apply_prompt_cache` | Adds `cache_control` to system / last tool / last message block; repeated prefix served from Anthropic's cache |
| opencode persistent session | `[provider.opencode] persistent_session` | `ai/opencode.rs` (`PersistState`, `complete_stream_local_persistent`) | Local mode only: reuse one server `session_id`, send only new user/tool turns; reset on `/clear` or system-prompt change; one stale-session retry; a new session gets the whole conversation |
| Hybrid history-window mgmt | `[history]` | `history.rs` + `agent/compaction.rs::maybe_compact_history` | Summarize old span, or drop its oldest messages if there is no summary; a summary that does not fit is left out; keeps system prefix + recent N turns |

All three are independent and additive; with every flag off the request
bodies and history handling are byte-for-byte unchanged.

§8.1 – §8.3 below cover separate subsystems — the child-process backend, the
self-update path and the MCP client — rather than further context-efficiency
features. They keep their numbers because released CHANGELOG entries cite them.

### 8.1 Child-process backends (`claude-cli`, `codex-cli`)

Every other backend is an HTTP client. These two instead spawn the locally
installed program and exchange JSON with it over pipes. For `claude-cli` that
puts two things outside agent-cli's control:

- **Tools.** In the default `delegation` mode Claude Code executes its own
  tools and reports them afterwards, so `ai/claude_code/lines.rs` never converts a
  `tool_use` block into `ProviderEvent::ToolUse` — doing so would make
  `agent/call.rs` run the same command a second time. The approval flow of §3.3 does
  not apply to them. `gateway` mode and `tools = []` pass
  `--tools "" --strict-mcp-config`, which leaves neither built-in tools nor the
  MCP servers of the user's Claude account and settings; only an `--mcp-config`
  in `extra_args` and the tools of agent-cli named in `agent_tools` still count.
- **Process lifetime.** `delegation` + `stream` + `session = "persistent"`
  keeps one resident child for the conversation, fed one JSON line per turn and
  guarded by a per-turn timeout; every other combination spawns one child per
  turn. The prompt is a JSON line on stdin in every combination, never an
  argument. Children are spawned with `kill_on_drop`, so agent-cli's exit paths
  in §7 leave no child behind; only a `SIGKILL` of agent-cli itself skips that.

Text and thinking deltas arrive as Anthropic-shaped SSE wrapped in
`stream_event`, so `ai/claude.rs::handle_frame` is reused after one unwrap.
See [`doc/providers/claude-cli.md`](providers/claude-cli.md).

`codex-cli` follows the same delegation rule and differs in the exchange:

- **Transport.** The default is one resident `codex app-server` child with
  JSON-RPC in both directions, a part of Codex that is marked experimental.
  `items` and `oneshot` spawn one `codex exec --json` per turn, with the prompt
  as text on stdin. The transport never changes because of a failure: the error
  names `transport = "items"` as the way back.
- **Turns.** A turn ends only at the `turn/completed` of its own turn id.
  Messages of other threads and turns are ignored. A cancelled turn is stopped
  with `turn/interrupt`, and the connection is dropped, which ends the child,
  whenever its state is unknown (a timeout, a corrupt stream, an interrupt
  without an end).
- **Requests from Codex.** `approvalPolicy` is sent as `never` unless configured.
  Whatever Codex still asks for is refused at once and shown in the output, since
  an unanswered request would hold the turn.
- **Process lifetime.** Children are killed as above, but a shell command that
  Codex is running may outlive them.

`Provider::reset_conversation` is called when the history is cleared, so that
`/clear` also starts a new conversation in both programs. See
[`doc/providers/codex-cli.md`](providers/codex-cli.md).

**Tools of agent-cli in both programs (`agent_tools`).** The calls come in over
the pipes agent-cli already holds. There is no server process, port or socket,
and no other process can connect.

| | Offered with | Call and answer |
|---|---|---|
| `claude-cli` | `--mcp-config` with a server `agent-cli` of the type `sdk`, and the allow rule `mcp__agent-cli__*` | `control_request` with an MCP message on stdout, `control_response` on stdin |
| `codex-cli` | `dynamicTools` in `thread/start`, namespace `agent_cli` | the server request `item/tool/call` and its answer |

- **Selection.** `ai/hosted.rs` picks the tools that `agent_tools` names from
  those of the `ToolRegistry`. Without the key the default list applies only in the
  interactive start, whose sub-agents can pass a question on to the user. A backend passes on only calls of tools it offered;
  Codex's must also belong to the running thread and turn.
- **Event.** A call becomes `ProviderEvent::HostedCall { name, args, reply }`.
  Unlike `ToolUse` it does not end the answer. `process_turn` goes on reading the
  stream while `run_call`, which both kinds of call share, applies
  `[permissions]`, asks, runs the tool and logs it. The result goes back through
  `reply`, exactly once. Hosted calls run one at a time, in the order they came.
- **Not run.** If the event is ignored, the program gets an error as the answer.
  If the program withdraws the call or the turn ends, the question closes and a
  running tool is abandoned, which ends a `bash` or `monitor` command.
- **Time limit.** The clock of the turn stands still while a call is open.
  `max_tool_iterations` does not count hosted calls.
- **Conversation.** The tools are fixed when a session or thread starts. Another
  list starts a new one with the whole conversation, as another system prompt
  does. The calls and their results are part of agent-cli's own history.
- **Cancel.** A cancelled `claude-cli` turn takes its child with it, because the
  rest of its answer would be read as the next turn's.

### 8.2 Self-update (`update`)

`src/update.rs` implements `agent-cli update`. It has a **pure core** (semver
parse/compare, `owner/repo` from `CARGO_PKG_REPOSITORY`, tag extraction from the
GitHub JSON, and install-prefix derivation from `current_exe()`) wrapped by three
thin I/O edges: a `reqwest` GET to the GitHub releases API (`releases/latest`,
falling back to `tags`), a `cargo install --git <repo> --branch|--tag <ref>
agent-cli --root <prefix>`, and a `--version` verify of the result. The target
ref comes from the pure `target_ref`, which defaults to `DEFAULT_REF` (`main`)
when `--ref` is absent, so a bare `agent-cli update` equals `--ref main`; the
release lookup is then only the banner, and `--check` is the one path that
requires it.

Because agent-cli publishes no prebuilt binaries — installation is a source build
(`install.sh` → `cargo install`, §[Install](../README.md#install)) — the update
mirrors that: it rebuilds from the target ref into the running binary's prefix
(the grandparent of `<prefix>/bin/agent-cli`). `cargo install` builds to a temp
dir and moves the binary into place, so the self-replace is atomic; success is
claimed only after the new binary answers `--version`. The command needs `cargo`
on `PATH` and is Linux-only, like the installer. `--check` performs only the
lookup/compare and writes nothing.

`src/aiprj.rs` implements `--setup-aiprj` in a similar way. `main` calls it before the
configuration is resolved, so a missing or broken file does not stop it. It looks for
the files the installer of aiprj would replace and asks, fetches `install.sh` of the
branch in `AIPRJ_BRANCH` (default `main`) with `reqwest`, and runs `sh <script> --
<DIR>` with an empty stdin. The script lies alone in a temporary directory, because
beside a checkout of aiprj it would install that one. The installer has a process group
of its own: on `Ctrl-C` or another signal, and at every other end, the whole group is
ended, so no `curl`, `tar` or `cp` goes on writing into the project. The directory is
removed after that. The copying is left to the installer, so that its rules are in
one place. Afterwards the installed `config.toml` is read for the notice about
`auto_approve_tools` and `spawn`, and a second notice says what to do
if there is no user-level configuration: `agent-cli setup`, or first the repair of a
link that leads nowhere.

### 8.3 MCP access (`mcp`)

`src/mcp/` implements a **Model Context Protocol client**. It plugs into the
existing tool architecture at a single seam — the `ToolRegistry` — so an MCP tool
is indistinguishable from a built-in to the agent loop (dispatch already keys off
the registry map key, not the trait name).

- **Pure core** (`src/mcp/proto.rs`): tool-name mangling (`mcp__<server>__<tool>`
  + sanitization), JSON-RPC 2.0 request/notification construction, reply parsing
  (`result` vs `error`), and shaping of `tools/list` / `tools/call` results —
  all unit-tested without a process.
- **Thin edges** (`src/mcp/client.rs`, `src/mcp/http.rs`): `McpClient` is
  generalised over an `McpTransport` seam; the handshake (`initialize` →
  `notifications/initialized` → `tools/list`) and every call are shared and
  bounded by `init_timeout_ms`. Two backends implement the seam:
  - `StdioTransport` (`client.rs`) — spawns the server and speaks
    newline-delimited JSON-RPC over stdin/stdout; a background task routes
    replies by request `id`; dropping it kills the child and stops the reader.
  - `HttpTransport` (`http.rs`) — MCP **Streamable HTTP**: POSTs JSON-RPC to the
    server `url` and reads either a single `application/json` reply or a
    `text/event-stream` (SSE) stream (assembled with the shared `SseAccumulator`
    from `src/ai/stream.rs`), selecting the message matching the request `id`. It
    captures the `Mcp-Session-Id` and negotiated protocol version from the
    `initialize` response and echoes them on later requests, sends static /
    Bearer (`api_key_env`) auth headers, and ends the session with a best-effort
    `DELETE` on drop.
- **Registration** (`src/mcp/mod.rs`): `connect_all` connects every enabled
  server (fail-soft — a bad server is logged and skipped), wraps each discovered
  tool as an `McpTool` (`Arc<dyn Tool>` holding an `Arc<McpClient>`), and returns
  them; `ToolRegistry::attach` inserts them under their namespaced key, honoring
  the persona allow/deny filter. `run` / `serve` call this right after the
  synchronous `ToolRegistry::build`. Invoking an `McpTool` forwards to the
  server's `tools/call`; an MCP `isError` (or a JSON-RPC error) is surfaced as a
  tool error, not a hard failure. `probe_all` backs `agent-cli mcp list` and the
  `doctor` MCP check.

The registry is owned by the `Agent` for the session, so the `McpClient` handles
(and any subprocesses) live until the session ends, then drop and are cleaned up.
No new dependency is added (JSON-RPC over `tokio::process` / `reqwest` +
`SseAccumulator`); the stdio and Streamable-HTTP transports and MCP tools are
supported (not resources/prompts, OAuth, or the legacy HTTP+SSE transport);
Linux-only.

## 9. Target OS

Linux only. The implementation assumes Unix domain sockets, `XDG_RUNTIME_DIR`, `/proc/<pid>`, and `tokio::signal::unix`.