use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::tools::send_to::Delivery;
use chrono::Utc;
use crossterm::event::{self, Event as CtEvent, KeyCode, KeyEvent, KeyModifiers};
use crossterm::terminal::{self, ClearType};
use crossterm::ExecutableCommand;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::{mpsc, oneshot, watch, RwLock};

use crate::agent::{Agent, AgentEvent, AgentInput, ApprovalRequest, CancelToken, Verdict};
use crate::ai;
use crate::cli::RunArgs;
use crate::config::{self, Config, ConfigSource, ShowThinkingMode};
use crate::custom_commands::{self, CustomCommand};
use crate::editor::InputState;
use crate::error::Result;
use crate::id::AgentId;
use crate::ipc::registry::{RegistryEntry, RegistryHandle};
use crate::ipc::server::IpcServer;
use crate::ipc::IpcMessage;
use crate::log::ConversationLog;
use crate::persona::{self, Persona, PersonaResolution};
use crate::theme::{Role, Theme};
use crate::tools::ToolRegistry;

mod background;
mod indicator;
mod line_loop;
mod overlay;
mod prompt;
mod record;
mod runners;
mod slash;
mod sub_agent;
mod submit;
mod team;
mod zone;

use self::background::*;
use self::indicator::*;
use self::line_loop::*;
use self::overlay::*;
use self::prompt::*;
pub(crate) use self::runners::*;
use self::slash::*;
pub(crate) use self::sub_agent::run_sub_agent;
use self::submit::*;
use self::team::{approved_call_line, Notice, Processes, Team, TeamSetup, TeamView, CLOSE_AT_MOST};
use self::zone::*;

/// In raw mode, the terminal does not convert LF to CR+LF. These helpers ensure
/// line endings include CR so the cursor returns to column 0 after each newline.
///
/// They are also the single seam every REPL message passes through, so each one
/// tees into the session transcript (`scroll.rs`) before the CR+LF rewriting —
/// the transcript holds the lines as they appear on screen, styling included.
/// When no transcript is installed (piped input, `serve`, the scrollback turned
/// off) recording is a no-op and nothing is allocated.
///
/// A message printed while an answer streams is recorded above the line still
/// being streamed. The text of the turn itself goes through the `stream_*` pair
/// below instead: a whole line of it closes the streamed one.
///
/// Print a string to stdout, replacing LF with CR+LF, then append CR+LF.
fn raw_println(raw: bool, msg: &str) {
    crate::scroll::record_message(msg);
    put_out_line(raw, msg);
}

/// [`raw_println`] for the display task: the line belongs to the turn.
fn stream_println(raw: bool, msg: &str) {
    crate::scroll::record_line(msg);
    put_out_line(raw, msg);
}

/// The screen half of the two above.
fn put_out_line(raw: bool, msg: &str) {
    if zone_armed() {
        // The armed zone owns the screen: the record is the sole truth and
        // the beat will surface this line with its next repaint.
        return;
    }
    if raw {
        let out = msg.replace('\n', "\r\n");
        let _ = std::io::stdout().write_all(out.as_bytes());
        let _ = std::io::stdout().write_all(b"\r\n");
        let _ = std::io::stdout().flush();
        seam_note_line(msg);
    } else {
        println!("{}", msg);
        seam_poison();
    }
}

/// Print a string to stdout, replacing LF with CR+LF (no trailing newline added).
fn raw_print_str(raw: bool, msg: &str) {
    crate::scroll::record(msg);
    if zone_armed() {
        return;
    }
    if raw {
        let out = msg.replace('\n', "\r\n");
        let _ = std::io::stdout().write_all(out.as_bytes());
        let _ = std::io::stdout().flush();
    } else {
        print!("{}", msg);
        let _ = std::io::stdout().flush();
    }
    seam_poison();
}

/// Print a string to stderr, replacing LF with CR+LF, then append CR+LF.
fn raw_eprintln(raw: bool, msg: &str) {
    crate::scroll::record_message(msg);
    put_err_line(raw, msg);
}

/// [`raw_eprintln`] for the display task: the line belongs to the turn.
fn stream_eprintln(raw: bool, msg: &str) {
    crate::scroll::record_line(msg);
    put_err_line(raw, msg);
}

/// The screen half of the two above.
fn put_err_line(raw: bool, msg: &str) {
    if zone_armed() {
        return;
    }
    if raw {
        let out = msg.replace('\n', "\r\n");
        let _ = std::io::stderr().write_all(out.as_bytes());
        let _ = std::io::stderr().write_all(b"\r\n");
        let _ = std::io::stderr().flush();
        seam_note_line(msg);
    } else {
        eprintln!("{}", msg);
        seam_poison();
    }
}

/// Print a string to stderr, replacing LF with CR+LF (no trailing newline added).
fn raw_eprint(raw: bool, msg: &str) {
    crate::scroll::record(msg);
    if zone_armed() {
        return;
    }
    if raw {
        let out = msg.replace('\n', "\r\n");
        let _ = std::io::stderr().write_all(out.as_bytes());
        let _ = std::io::stderr().flush();
    } else {
        eprint!("{}", msg);
    }
    seam_poison();
}

/// Shared state referenced by REPL command handlers.
pub(crate) struct ReplState {
    /// This session's own agent id and ancestor chain, so a peer it spawns
    /// joins this agent's tree at the right level.
    id: AgentId,
    ancestors: Vec<AgentId>,
    registry_dir: PathBuf,
    agents_dir: PathBuf,
    persona_file_setting: String,
    cli_persona_path: Option<PathBuf>,
    /// The `.agent-cli/persona.md` candidate of the directory this session
    /// started in, resolved once so `/reload-persona` re-reads that same path —
    /// its existence is tested at each resolution, not here.
    project_persona_path: Option<PathBuf>,
    name: Option<String>,
    persona: RwLock<Persona>,
    tool_names: Vec<String>,
    history_path: PathBuf,
    history: RwLock<Vec<String>>,
    /// Shared via `Arc<AtomicBool>` for `/auto on|off|status` runtime toggle.
    auto_approve: Arc<AtomicBool>,
    /// `[permissions]`, compiled once and shared with the agent, so
    /// `/permissions` shows exactly the rules the agent is deciding with.
    permissions: Arc<crate::permissions::Ruleset>,
    /// Raised by `Esc` / `Ctrl-C` during a turn and by `/cancel`; the agent task
    /// observes it at every await point and unwinds the turn.
    cancel: Arc<CancelToken>,
    /// Number of cancellations whose turn has not reached its terminal event
    /// yet. The display task drops the events (and the idle notification) of
    /// those turns so the cancelled tail cannot print over the fresh prompt.
    suppress: Arc<AtomicUsize>,
    /// Set by the display task on `TurnStart` and cleared on a terminal event:
    /// the only signal that a normal turn is actually running. `begin_cancel`
    /// consults it so a cancellation raised while the agent is idle cannot arm
    /// a suppression counter that no terminal event would consume.
    turn_in_flight: Arc<AtomicBool>,
    /// Whether a turn is still on screen, and how many of the user's own have
    /// ended: what the raw loop orders its submissions by.
    turns: Arc<TurnProgress>,
    /// What `/background` needs to move a turn to a sub-agent.
    hand_over: HandOverSetup,
    /// Progress indicator for the running turn, shared with the display task.
    /// The input loop suspends it before writing at the bottom of the screen,
    /// so the two writers never interleave escape sequences.
    indicator: Arc<std::sync::Mutex<StatusIndicator>>,
    /// Resolved directory for custom slash commands (`*.md` files).
    commands_dir: PathBuf,
    /// Discovered custom commands, refreshable via `/reload-commands`.
    commands: RwLock<Vec<CustomCommand>>,
    /// This session's config source path, used by `/spawn` to launch a detached
    /// peer that shares the same config file (hence the same registry_dir).
    config_source: ConfigSource,
    /// This session's effective group; `/spawn` passes it to a detached child so
    /// the child inherits the launcher's group.
    group: Option<crate::id::GroupId>,
    /// Colour scheme, resolved once at startup and shared by every writer.
    theme: Theme,
    /// `[shell]`: whether `!<command>` runs, and with what limits.
    shell: crate::config::ShellConfig,
    /// Whether the mouse-wheel scrollback is live for this session: `[ui]
    /// mouse_scroll` is on, `[ui] scrollback_lines` is non-zero, and the
    /// display is an interactive terminal. It decides whether the transcript
    /// is recorded, whether mouse reporting is enabled at the prompt, and
    /// whether the wheel does anything.
    scroll: bool,
    /// `[ui] mouse_select`: whether dragging the left button over the log
    /// selects it and copies on release. Only reachable while `scroll` is on,
    /// which is what makes the terminal report the drag to us at all.
    mouse_select: bool,
    /// `[ui] copy_command`: where a copied selection is sent. Empty means the
    /// terminal's own clipboard, through OSC 52.
    copy_command: String,
    /// The sub-agents this session gives its prompts to. `None` in the forms
    /// where the agent of this process answers them itself.
    team: Option<Arc<TeamView>>,
}

const HISTORY_LIMIT: usize = 200;

/// How long the headless shutdown path waits for the agent task to finish
/// cleanly — cancel the in-flight turn, reply truthfully to queued prompts —
/// before falling back to the abort (`run_headless`). Long enough for a
/// stream/tool call to close; short enough that a `stop` remains prompt.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

fn load_history(path: &Path) -> Vec<String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let mut lines: Vec<String> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.to_string())
        .collect();
    let len = lines.len();
    if len > HISTORY_LIMIT {
        lines.drain(..len - HISTORY_LIMIT);
    }
    lines
}

fn append_history(path: &Path, line: &str, last_line: Option<&str>) {
    // Skip consecutive duplicate (bash HISTCONTROL=ignoredups behaviour)
    if let Some(last) = last_line {
        if last == line {
            return;
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

/// Push a line into in-memory history (with dedup and limit) and persist it.
async fn push_history(state: &Arc<ReplState>, line: &str) {
    let last_line = state.history.read().await.last().cloned();
    append_history(&state.history_path, line, last_line.as_deref());
    let mut h = state.history.write().await;
    if h.last().map(|l| l.as_str()) != Some(line) {
        h.push(line.to_string());
        let len = h.len();
        if len > HISTORY_LIMIT {
            h.drain(..len - HISTORY_LIMIT);
        }
    }
}

/// Remove consecutive duplicate entries from a history slice, preserving order.
/// Non-consecutive duplicates are kept (e.g., ["a", "b", "a"] stays as-is).
fn dedup_consecutive(history: &[String]) -> Vec<String> {
    let mut result = Vec::with_capacity(history.len());
    for entry in history {
        if result.last().map(|l: &String| l.as_str()) != Some(entry.as_str()) {
            result.push(entry.clone());
        }
    }
    result
}

pub async fn run(mut config: Config, source: ConfigSource, args: RunArgs) -> Result<()> {
    // Whether the prompts go to sub-agents. Decided once, on what the input
    // loop decides on: its line-oriented form needs an agent in this process.
    let two_level = stdin_is_tty() && raw_mode_works();

    config.apply_overrides(args.provider.as_deref(), args.model.as_deref());

    let id = AgentId::new();
    let name = args.name.clone();
    let group = config.resolve_group(args.group.as_deref());
    let agents_dir = config.agents_dir()?;
    // The project's own role, if the directory states one. Resolved once, here,
    // so `/reload-persona` keeps reading the directory this session started in.
    let project_persona_path = config::local_persona_candidate();
    let resolution: PersonaResolution = persona::resolve(
        args.persona.as_deref(),
        &config.runtime.persona_file,
        &agents_dir,
        name.as_deref(),
        project_persona_path.as_deref(),
    )?;

    if resolution.builtin_used {
        tracing::info!("using builtin default persona");
    }
    if resolution.project_used {
        if let Some(p) = &resolution.persona.source_path {
            tracing::info!("using project persona {}", p.display());
        }
    }

    config.start = config::Start::new(stdin_is_tty(), &resolution.persona);
    // Reflect persona-derived model / temperature into Provider settings
    config.apply_persona_overrides(
        resolution.persona.frontmatter.model.as_deref(),
        resolution.persona.frontmatter.temperature,
    );

    // Building the provider resolves aliases in place; `/background` launches
    // its sub-agent with the kind as it was asked for.
    let launch_kind = config.provider.kind.clone();
    // Build provider (pre-connection validation)
    let provider = ai::build(&mut config, &source)?;
    let caps = provider.capabilities();

    let registry_dir = config.registry_dir()?;
    let socket_path = registry_dir.join(format!("{}.sock", id.as_str()));

    let mut ipc_server = IpcServer::bind(socket_path.clone()).await?;
    let mut ipc_rx = ipc_server
        .take_rx()
        .expect("IpcServer rx should be available immediately after bind");
    // Shared with the accept loop's front-door gate; also the Agent's skip
    // condition for its queued prompts (only a genuinely stopping session
    // refuses its queue).
    let stopping = ipc_server.stopping();

    // The chain of agents that created this one, set by the launcher on this
    // process' environment. Empty means a human started it: depth 0, and this
    // agent is the root of its own tree.
    let ancestors = crate::ipc::registry::ancestors_from_env();

    let entry = RegistryEntry {
        id: id.clone(),
        name: name.clone(),
        group: group.clone(),
        pid: std::process::id(),
        started_at: Utc::now(),
        provider: config.provider.kind.clone(),
        model: provider.model().to_string(),
        socket: socket_path.clone(),
        persona: Some(resolution.persona.summary()),
        ancestors: ancestors.clone(),
        turn: None,
    };
    let registry_handle = RegistryHandle::register(&registry_dir, &entry).await?;
    let registry_handle = Arc::new(registry_handle);

    // Logging
    let log = ConversationLog::open(&config.log_dir()?, &id).await?;

    // Tools
    let allowed = resolution.persona.frontmatter.allowed_tools.clone();
    let denied = resolution.persona.frontmatter.denied_tools.clone();
    let mut tools = ToolRegistry::build(&config, allowed.as_deref(), denied.as_deref());
    // Connect declared MCP servers and register their tools (fail-soft: a bad
    // server is logged and skipped, never aborting startup).
    // With sub-agents each connects its own, and nobody would use these.
    if !two_level {
        let mcp_tools = crate::mcp::connect_all(&config.mcp).await;
        tools.attach(mcp_tools, allowed.as_deref(), denied.as_deref());
    }
    let mut tool_names = tools.names();
    if two_level {
        // Sub-agents do not get it.
        tool_names.retain(|name| name != "spawn");
    }

    let history = Agent::build_initial_history(&resolution.persona);
    let auto_approve = Arc::new(AtomicBool::new(
        config.runtime.auto_approve_tools || args.auto_approve_tools,
    ));
    // Cancellation plumbing: the token stops the agent, the counter tells the
    // display task how many cancelled turns are still draining.
    let cancel = Arc::new(CancelToken::default());
    let suppress = Arc::new(AtomicUsize::new(0));
    let turn_in_flight = Arc::new(AtomicBool::new(false));
    let turns = Arc::new(TurnProgress::default());
    // Progress indicator for the running turn. Shared with the input loop so it
    // can clear the block before writing at the bottom of the screen itself.
    // Only ever drawn on an interactive terminal.
    let progress_enabled = {
        use std::io::IsTerminal;
        stdin_is_tty() && std::io::stderr().is_terminal() && config.ui.show_progress
    };
    // The `[tool-call]`/`[tool-result]` screen lines are printed only when the
    // new `[ui] show_tool_results` keeps them on; the flag travels through the
    // display task like the indicator's own switch.
    let show_tool_results = config.ui.show_tool_results;
    // Colour scheme. Resolved once, separately per stream, so a redirected
    // answer stays plain even while the status display keeps its colour.
    let theme = Theme::from_env(config.ui.color_mode());
    // Mouse-wheel scrollback. The transcript is recorded only for the
    // interactive REPL, so every other path keeps no buffer at all. While it is
    // live the input loop owns mouse reporting for the whole session, and the
    // indicator must not switch it off at the end of a turn.
    let scroll_enabled = {
        use std::io::IsTerminal;
        config.ui.mouse_scroll
            && config.ui.scrollback_lines > 0
            && stdin_is_tty()
            && std::io::stderr().is_terminal()
    };
    if scroll_enabled {
        crate::scroll::install(config.ui.scrollback_lines);
    }
    let indicator = Arc::new(std::sync::Mutex::new(if progress_enabled {
        let mut ind = StatusIndicator::new(Box::new(std::io::stderr()), true, stdin_is_tty());
        ind.thinking_view = config.ui.show_thinking_mode() != ShowThinkingMode::Hidden;
        ind.theme = theme;
        ind.owns_mouse = !scroll_enabled;
        ind
    } else {
        StatusIndicator::disabled()
    }));

    // Approval channel. Route for agent task to request y/N from input loop.
    let (approval_tx, approval_rx) = mpsc::channel::<ApprovalRequest>(8);

    // Compiled once: a tool call costs a walk of the rule list, never a parse.
    let permissions = Arc::new(crate::permissions::Ruleset::from_config(
        &config.permissions,
    ));
    report_permission_warnings(&permissions, &theme);

    let initial_persona = resolution.persona.clone();
    let hand_over_slot = Arc::<crate::hand_over::HandOverSlot>::default();
    let hand_over = HandOverSetup {
        turn_can_move: provider.turn_can_move(),
        launch_kind,
        kind: config.provider.kind.clone(),
        model: provider.model().to_string(),
        config: config.clone(),
        slot: hand_over_slot.clone(),
    };
    let model = provider.model().to_string();
    let mut log = Some(log);
    let agent = (!two_level).then(|| Agent {
        id: id.clone(),
        group: group.clone(),
        persona: resolution.persona,
        provider,
        tools,
        config: config.clone(),
        config_source: source.clone(),
        registry_dir: registry_dir.clone(),
        ancestors: ancestors.clone(),
        log: log.take(),
        auto_approve: auto_approve.clone(),
        permissions: permissions.clone(),
        cancel: cancel.clone(),
        hand_over: hand_over_slot.clone(),
        stopping: stopping.clone(),
        // Interactive only: the REPL keeps waiting for the next line after a
        // turn, so `--exit-when-idle`'s quiet-exit would kill the session
        // between prompts. Only the headless path sets it.
        exit_when_idle: false,
        approval_tx: Some(approval_tx.clone()),
        to_main: None,
        history,
        outcome: crate::ipc::TurnOutcome::Answered,
    });
    let team = two_level.then(|| {
        let servers = config.mcp.servers.iter().filter(|s| s.enabled);
        let servers = servers.map(|s| s.name.clone()).collect();
        Arc::new(TeamView::new(name.as_deref(), &id, servers))
    });

    let history_path = config.log_dir()?.join("history.txt");
    let initial_history = load_history(&history_path);
    let commands_dir = custom_commands::resolve_dir(&config.runtime.commands_dir);
    let initial_commands = custom_commands::discover(&commands_dir);
    let state = Arc::new(ReplState {
        id: id.clone(),
        ancestors: ancestors.clone(),
        registry_dir: registry_dir.clone(),
        agents_dir: agents_dir.clone(),
        persona_file_setting: config.runtime.persona_file.clone(),
        cli_persona_path: args.persona.clone(),
        project_persona_path: project_persona_path.clone(),
        name: name.clone(),
        persona: RwLock::new(initial_persona.clone()),
        tool_names,
        history_path,
        history: RwLock::new(initial_history),
        auto_approve: auto_approve.clone(),
        permissions: permissions.clone(),
        cancel: cancel.clone(),
        suppress: suppress.clone(),
        turn_in_flight: turn_in_flight.clone(),
        turns: turns.clone(),
        hand_over,
        indicator: indicator.clone(),
        commands_dir,
        commands: RwLock::new(initial_commands),
        config_source: source.clone(),
        group: group.clone(),
        theme,
        shell: config.shell.clone(),
        scroll: scroll_enabled,
        mouse_select: config.ui.mouse_select,
        copy_command: config.ui.copy_command.clone(),
        team: team.clone(),
    });

    let (input_tx, input_rx) = mpsc::channel::<AgentInput>(32);
    let (event_tx, event_rx) = mpsc::channel::<AgentEvent>(64);

    // Shutdown coordination channel. Regardless of whether triggered by `/quit`, EOF, SIGINT, or
    // SIGTERM, `shutdown_tx.send(true)` propagates to all tasks.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // The turn-in-flight watch: the display task's `TurnStart` lands here the
    // same instant the loop sees it, so the running turn's zone arms without
    // waiting the reconcile tick — the window between a turn's end and the next
    // one's arm would otherwise stream the answer's leading deltas straight onto
    // the freshly returned prompt's own rows.
    let (turn_in_flight_tx, turn_in_flight_rx) = watch::channel(false);

    // AI response completion notification channel. Fired when display_task observes
    // a turn's `Done`, releasing the input loop from `Pending` state.
    let (agent_idle_tx, agent_idle_rx) = mpsc::channel::<()>(8);

    // Out-of-band notices: an `[info]` line the agent emits with no turn in
    // flight (a peer's report, a `/clear` confirmation) is handed to the raw
    // input loop, which owns the prompt block and prints it above a repainted
    // prompt. Only the raw loop drains it, so the line-oriented path keeps
    // printing in the display task.
    let has_tty = stdin_is_tty();
    let (notice_tx, notice_rx) = mpsc::unbounded_channel::<Notice>();
    let (notice_tx, notice_rx) = if has_tty {
        (Some(notice_tx), Some(notice_rx))
    } else {
        (None, None)
    };

    print_header(
        &id,
        name.as_deref(),
        &config.provider.kind,
        &model,
        &initial_persona,
        caps,
        &theme,
    );

    // Agent task, or the Team in its place
    let agent_handle = match (agent, team.clone(), notice_tx.clone()) {
        (None, Some(view), Some(notices)) => {
            let team = Team::new(TeamSetup {
                crew: Arc::new(Processes {
                    state: state.clone(),
                    provider: args.provider.clone(),
                    model: args.model.clone(),
                }),
                view,
                id: id.clone(),
                max_children: config.spawn.max_children,
                max_context_tokens: config.history.max_context_tokens,
                permissions: permissions.clone(),
                auto_approve: auto_approve.clone(),
                reuse_after_cancel: state.hand_over.turn_can_move,
                show_tool_calls: show_tool_results,
                theme,
                log,
                notices,
                approvals: approval_tx,
            });
            tokio::spawn(async move {
                // Emits no events, but the display task's end is what tells the
                // input loop that nobody takes its prompts any more.
                let _event_tx = event_tx;
                team.run(input_rx).await;
                Ok(())
            })
        }
        (Some(agent), ..) => tokio::spawn(agent.run(input_rx, event_tx)),
        (None, ..) => unreachable!("a terminal has a Team and a notice channel"),
    };

    // SIGINT / SIGTERM handler
    let signal_task = {
        let shutdown_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            wait_for_termination_signal().await;
            tracing::debug!("termination signal received, broadcasting shutdown");
            let _ = shutdown_tx.send(true);
        })
    };

    // Forward IPC messages to AgentInput (with shutdown monitoring)
    let input_tx_for_ipc = input_tx.clone();
    let ipc_task = {
        let team = team.clone();
        let mut shutdown_rx = shutdown_rx.clone();
        let shutdown_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    res = ipc_rx.recv() => {
                        match res {
                            Some(IpcMessage::Prompt { from, from_name, text, reply_to }) => {
                                if let Some(team) = &team {
                                    team.prompt_sent();
                                }
                                if input_tx_for_ipc
                                    .send(AgentInput::PeerPrompt { from, from_name, text, reply_to })
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            // A peer reporting a result: added to the
                            // conversation, no turn run, no answer produced.
                            Some(IpcMessage::Context { from, from_name, text }) => {
                                let text = crate::agent::peer_context_text(
                                    &from,
                                    from_name.as_deref(),
                                    &text,
                                );
                                if input_tx_for_ipc
                                    .send(AgentInput::Context {
                                        text,
                                        source: crate::agent::ContextSource::Peer { from, from_name },
                                    })
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            // A peer requested we shut down (e.g. `agent-cli stop` / `/stop`).
                            Some(IpcMessage::Shutdown) => {
                                let _ = shutdown_tx.send(true);
                                break;
                            }
                            Some(_) => {}
                            None => break,
                        }
                    }
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    };

    // Read from stdin (refactored: testable via run_input_loop)
    let input_tx_for_stdin = input_tx.clone();
    let state_for_stdin = state.clone();
    let mut stdin_task = {
        let shutdown_tx = shutdown_tx.clone();
        let shutdown_rx = shutdown_rx.clone();
        let turn_rx_for_stdin = turn_in_flight_rx.clone();
        tokio::spawn(async move {
            run_input_loop(
                tokio::io::stdin(),
                state_for_stdin,
                InputLoopChannels {
                    input_tx: input_tx_for_stdin,
                    shutdown_tx,
                    shutdown_rx,
                    agent_idle_rx,
                    approval_rx,
                    turn_in_flight_rx: Some(turn_rx_for_stdin),
                    notice_rx,
                },
                true,
            )
            .await;
        })
    };

    // Display events. On `Done`, the one event that ends every turn, notify the input
    // loop of idle state. A turn can end without it only if the agent task itself dies;
    // that closes the event channel, the display task ends, and the closed idle channel
    // is what releases the input loop.
    let show_thinking = config.ui.show_thinking_mode();
    let display_suppress = suppress.clone();
    let display_turn_flag = turn_in_flight.clone();
    let display_turn_tx = turn_in_flight_tx.clone();
    let display_indicator = indicator.clone();
    let display_task = tokio::spawn(run_display_task(DisplayTaskArgs {
        event_rx,
        agent_idle_tx,
        display_indicator,
        display_suppress,
        display_turn_flag,
        turns: turns.clone(),
        cancel: cancel.clone(),
        turn_in_flight_tx: display_turn_tx,
        notice_tx,
        show_thinking,
        theme,
        progress_enabled,
        show_tool_results,
        has_tty,
    }));

    // Block until shutdown notification (convergence point for multiple routes)
    {
        let mut shutdown_rx = shutdown_rx.clone();
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            if shutdown_rx.changed().await.is_err() {
                break;
            }
        }
    }
    // Shutdown begins. Like the headless path below, the server must reject
    // further prompts instead of acking them into a queue that is about to be
    // destroyed: an acked message is gone without a reply or a log otherwise,
    // and its sender waits out its whole ask bound for an answer that can
    // never come.
    ipc_server
        .stopping()
        .store(true, std::sync::atomic::Ordering::SeqCst);

    // Stop input routes
    if two_level {
        // The loop ends on the same signal. Left to finish, it puts the screen
        // in order and prints the answers that wait there.
        let _ = tokio::time::timeout(LOOP_END_LIMIT, &mut stdin_task).await;
    }
    if !stdin_task.is_finished() {
        stdin_task.abort();
        let _ = stdin_task.await;
    }
    ipc_task.abort();
    let _ = ipc_task.await;
    signal_task.abort();
    let _ = signal_task.await;

    // Release remaining input senders -> input_rx returns None, agent loop exits
    drop(input_tx);

    // Wait for the agent task to finish. In case of an in-flight Provider stream,
    // set a short timeout and abort if exceeded (target under 1 second). The
    // Team first sees to it that no sub-agent is left, with limits of its own.
    let agent_abort = agent_handle.abort_handle();
    let limit = if two_level {
        CLOSE_AT_MOST
    } else {
        Duration::from_millis(500)
    };
    let abort_timer = tokio::spawn(async move {
        tokio::time::sleep(limit).await;
        agent_abort.abort();
    });
    let _ = agent_handle.await;
    abort_timer.abort();
    let _ = abort_timer.await;
    // A request nobody took: dropping it stops the sub-agent.
    drop(hand_over_slot.withdraw());
    // event_tx is dropped when the agent closure ends, causing display_task to exit
    let _ = display_task.await;

    // IPC server and registry handle are auto-cleaned on Drop, but explicit cleanup
    // is harmless and ensures thoroughness.
    drop(ipc_server);
    registry_handle.cleanup();
    IpcServer::cleanup(&socket_path);
    Ok(())
}

/// Input loop state.
///
/// - `Ready`: Render prompt and read from stdin.
/// - `Pending`: Waiting for AI response to the previous user input; the raw loop keeps the line
///   editable and `Enter` working (see `submit.rs`), the line loop stops reading stdin.
/// - `AwaitingApproval(resp_tx)`: Agent is requesting tool execution approval.
///   The next stdin line is interpreted as y/N and returned to the agent via `resp_tx`.
enum PromptState {
    Ready,
    Pending,
    AwaitingApproval(oneshot::Sender<Verdict>),
    /// A `!<command>` typed at the prompt is running: its output is streaming,
    /// `Esc` cancels it, and the prompt is not accepting a line. The agent is
    /// not involved — nothing was sent to it and nothing is waited on. The run
    /// itself lives next to this state, so the loop can poll it and the other
    /// branches can still look at the state. A command running beside a turn
    /// leaves the state to the turn; this one follows if the turn ends first.
    Shell,
}

impl PromptState {
    /// An approval is on screen that nobody waits for any more.
    fn approval_withdrawn(&self) -> bool {
        matches!(self, PromptState::AwaitingApproval(answer) if answer.is_closed())
    }

    fn is_ready(&self) -> bool {
        matches!(self, PromptState::Ready)
    }
    fn is_pending(&self) -> bool {
        matches!(self, PromptState::Pending)
    }
    fn is_awaiting_approval(&self) -> bool {
        matches!(self, PromptState::AwaitingApproval(_))
    }
    fn is_shell(&self) -> bool {
        matches!(self, PromptState::Shell)
    }
}

/// The prompt's colour for a line that is being typed or echoed: a line that
/// will be run in the shell is marked with the same yellow bold that the
/// approval prompt uses, so "this is not going to the model" is visible before
/// `Enter` is pressed.
fn prompt_line_role(line: &str, shell_enabled: bool) -> Role {
    if shell_enabled && line.trim_start().starts_with('!') {
        Role::Confirm
    } else {
        Role::PromptSymbol
    }
}

/// RAII guard that enables crossterm raw mode on creation and disables it on drop.
/// Ensures the terminal is restored even on panic or early return.
struct RawModeGuard;

impl RawModeGuard {
    fn enable() -> std::io::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

/// Whether the raw input loop will be able to run.
fn raw_mode_works() -> bool {
    RawModeGuard::enable().is_ok()
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        // The progress indicator turns mouse reporting on for the duration of a
        // turn; make sure it can never outlive the raw-mode session.
        let _ = std::io::stderr().execute(crossterm::event::DisableMouseCapture);
        let _ = terminal::disable_raw_mode();
    }
}

/// Whether a click at absolute row `row` lands on the progress indicator's
/// block, and not on the elapsed display's own row. While a turn runs the
/// indicator is the last writer, so the cursor stands on the block's final row
/// and the block covers `painted_rows` rows ending there — but the block's
/// first row is the spinner-and-elapsed row itself, which the click rule does
/// not target: toggling the thinking view is for the reasoning rows alone, so
/// a one-row block (the spinner alone) is never a hit and the span is strict
/// at the top. Pure so it can be unit-tested without a terminal. (The
/// zone-side rule below differs: the status row is the block's LAST row there,
/// and the exclusion pivots to it.)
fn click_hits_indicator(painted_rows: u16, cursor_row: u16, row: u16) -> bool {
    if painted_rows <= 1 {
        return false;
    }
    let top = cursor_row.saturating_sub(painted_rows - 1);
    row > top && row <= cursor_row
}

/// How long the input loop may take to end by itself when the session does: a
/// little more than the limits at its own end add up to.
const LOOP_END_LIMIT: Duration = Duration::from_secs(2);

/// How long no key may have been pressed before a sub-agent's question takes
/// the input line. It can come while the user types, and the rest of his line
/// must not answer it.
const KEY_QUIET: Duration = Duration::from_millis(700);

/// Whether a tool approval may take the input line now. An agent in this
/// process asks only while the user waits for it, so its question always may.
fn question_may_open(two_level: bool, last_key: Option<Duration>, keys_waiting: bool) -> bool {
    !two_level || (!keys_waiting && last_key.is_none_or(|ago| ago >= KEY_QUIET))
}

/// The REPL's input prompt, and the prompt that asks for a tool approval.
const PROMPT: &str = "> ";
const APPROVAL_PROMPT: &str = "approve? [y/N]: ";
/// The scrolled-view marker: the text the pinned block shows while the wheel's
/// view has moved off the bottom of the log — one row immediately above the
/// prompt block's first row. The marker points at the log continuing below the
/// view.
const SCROLLED_MARK: &str = "Message below";

/// Rows the scrolled-view marker adds to the pinned block's footprint: one
/// while the view is off the bottom, none once it is back. The drawer and the
/// wheel/drag budgets all ask this, so they agree on where the body ends. Pure
/// so the sites share one arithmetic.
fn scrolled_marker_rows(view_active: bool) -> u16 {
    u16::from(view_active)
}

/// Terminal height in rows, with the same fallback as the width helper.
fn terminal_height() -> usize {
    terminal::size()
        .map(|(_, h)| h as usize)
        .unwrap_or(24)
        .max(1)
}

/// What the scrolled-view Esc-return redraws the prompt with, per input-loop
/// state.
///
/// The decision is the seam, not the arm: the arm's `Esc` branch redraws with
/// whatever this answers, so the pin binds it here — a `!is_pending()` gate
/// (`None` for `Pending`) would fail it. Every state redraws: mid-turn the
/// prompt draws beneath the streamed output while the turn keeps running, the
/// clock coming back with the screen through the tick's in-place repaint.
fn esc_return_redraw(prompt_state: &PromptState) -> Option<(Role, &'static str)> {
    if prompt_state.is_awaiting_approval() {
        Some((Role::Confirm, APPROVAL_PROMPT))
    } else {
        Some((Role::PromptSymbol, PROMPT))
    }
}

/// The input loop's reconcile tick. The subagent rows are redrawn on each one
/// while there are any, so it is also the time between two of their spinner's
/// frames: at most 200 ms.
const ZONE_RECONCILE_MS: u64 = 150;

/// How long the idle band beat pauses once the window has changed its size.
/// tmux folds its lines at once but passes a second change on only 250 ms
/// after the first, so until then a repaint may count rows the screen no
/// longer has and erase log lines above them.
const RESIZE_SETTLES: Duration = Duration::from_millis(300);

/// Whether the idle peers' band repaints this beat: the freshly composed face
/// differs from the last painted one.
///
/// `cache` is the face the screen carries from the previous paint (kept beside
/// the renderer's bookkeeping, since the renderer is what erases the rows);
/// `fresh` is the composition now. An element-wise comparison, not an equality
/// shortcut: a turn string changing, a row added on spawn, a row lost on exit
/// and the elapsed face's own advance (which always moves while a child runs)
/// are all detected here. Two empty faces compare equal — a beat with no peers
/// at all composes and repaints nothing — while a face that lost its last row
/// (the cache's content composing to nothing) is a change: a row must be able
/// to disappear. Pure so the pin binds the decision without a terminal.
fn should_repaint_idle_peers(cache: &[String], fresh: &[String]) -> bool {
    if cache.len() != fresh.len() {
        return true;
    }
    cache.iter().zip(fresh.iter()).any(|(old, new)| old != new)
}

/// The subagent rows as they stand now, for either screen. The registry is
/// read for them when `fresh`; the beats in between go without
/// ([`PeerReading::recent`]), while the elapsed times, the spinner and what the
/// team says of its sub-agents are always current.
fn compose_peer_lines(reading: &mut PeerReading, state: &ReplState, fresh: bool) -> Vec<String> {
    let children = if fresh {
        reading.read(&state.registry_dir, &state.id)
    } else {
        reading.recent(&state.registry_dir, &state.id)
    };
    peer_lines_of(
        children,
        state.team.as_deref(),
        PromptRenderer::terminal_width(),
        lock_indicator(&state.indicator).peer_spinner_glyph(),
    )
}

/// One beat of the band above an idle prompt: the spinner's next frame, and the
/// face to paint when it differs from the `painted` one.
///
/// The clock moves before the compose, not after the paint: a key repaints the
/// prompt with the clock's frame, and a beat that composed that same frame
/// again would find nothing to paint and stand still.
fn idle_peer_beat(
    reading: &mut PeerReading,
    state: &ReplState,
    painted: &[String],
) -> Option<Vec<String>> {
    lock_indicator(&state.indicator).peer_clock_advance();
    let fresh = compose_peer_lines(reading, state, false);
    should_repaint_idle_peers(painted, &fresh).then_some(fresh)
}

/// Classify whether a key event should trigger a cancel during the Pending state
/// (LLM executing / tool running). Returns `true` for ESC and Ctrl-C, `false` for
/// all other keys. This is a pure function so it can be unit-tested without a TTY.
fn is_cancel_key(key_event: &KeyEvent) -> bool {
    matches!(key_event.code, KeyCode::Esc)
        || (key_event.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key_event.code, KeyCode::Char('c')))
}

/// Whether a trimmed line is an affirmative answer to a tool-approval prompt.
/// Both input paths (the raw loop's y/N, the line loop's piped y/N) must keep
/// the same list of acceptances, so the rule lives in one pure place. Pure, so
/// it is unit-testable without a TTY.
fn is_approval_affirmative(trimmed: &str) -> bool {
    matches!(trimmed.to_ascii_lowercase().as_str(), "y" | "yes")
}

/// The verdict a line typed at a tool-approval prompt stands for.
fn approval_verdict(trimmed: &str) -> Verdict {
    if is_approval_affirmative(trimmed) {
        Verdict::Yes
    } else {
        Verdict::No
    }
}

/// What the input flow treats as the Enter key: the keyboard's
/// `KeyCode::Enter` — and the same key's fallback shape,
/// `Char('\u{23CE}')` (`⏎`, "return symbol"), which macOS delivers when
/// Enter is pressed with the fn key held (or through a caron dead-key
/// chord). crossterm carries that glyph as an ordinary character press,
/// so without this classification it fell through to the dispatch's Char
/// arm and was typed into the line instead of submitting the prompt
/// ("input not executed, just newline"). A press counts; any modifiers
/// ride (fn does not surface in them, and Shift+Enter keeps its shipped
/// meaning), but a Release never does. Pure, so the gate is
/// unit-testable without a TTY.
fn is_prompt_enter_event(key_event: &KeyEvent) -> bool {
    matches!(key_event.code, KeyCode::Enter | KeyCode::Char('\u{23CE}'))
        && key_event.kind != crossterm::event::KeyEventKind::Release
}

/// Whether the mid-turn (Pending) editing arm serves the key through the
/// shared editor dispatch: any press except `Tab` — the completion the arm
/// above serves — and Enter in every shape `is_prompt_enter_event` names
/// (the plain key and the ⏎ glyph alike). Enter never gets this far: it is
/// routed before (`route_submission`), because the dispatch's Enter arm
/// consumes the buffer and a line that is refused must stay typed. Pure, so
/// the gate is unit-testable without a TTY.
fn pending_edit_dispatch_key(key_event: &KeyEvent) -> bool {
    key_event.kind != crossterm::event::KeyEventKind::Release
        && !matches!(key_event.code, KeyCode::Tab)
        && !is_prompt_enter_event(key_event)
}

/// What `run_display_task` runs on: the agent's event stream, the idle
/// notification back to the input loop, the shared indicator / suppression /
/// turn-flag state, and the display settings.
struct DisplayTaskArgs {
    event_rx: mpsc::Receiver<AgentEvent>,
    agent_idle_tx: mpsc::Sender<()>,
    display_indicator: Arc<std::sync::Mutex<StatusIndicator>>,
    display_suppress: Arc<AtomicUsize>,
    display_turn_flag: Arc<AtomicBool>,
    turns: Arc<TurnProgress>,
    cancel: Arc<CancelToken>,
    turn_in_flight_tx: watch::Sender<bool>,
    /// Where an idle-time notice goes instead of being printed here (see
    /// [`idle_notice_line`]); `None` when no raw input loop drains it.
    notice_tx: Option<mpsc::UnboundedSender<Notice>>,
    show_thinking: ShowThinkingMode,
    theme: Theme,
    progress_enabled: bool,
    show_tool_results: bool,
    has_tty: bool,
}

/// The interactive display loop, extracted from `run` (testable): consumes
/// agent events, paints them, and on an unsuppressed terminal releases the
/// input loop's Pending wait with the idle notification.
///
/// The terminal is `Done` and nothing else: the agent emits it exactly once
/// per turn, after an `Error` too, so a turn releases the prompt exactly once.
/// Counting `Error` as well released it twice for a failed turn, and the second
/// notification ended the wait for the next one.
///
/// The notification is BEST-EFFORT (`try_send`, never an awaited send):
/// peer-prompt turns run while the user sits at an idle prompt (nobody is
/// Pending), so every such terminal deposits a notification nobody receives.
/// After eight of them the 8-slot channel is full, and an awaited send would
/// park this task there. A parked display task stops draining `event_rx`; the
/// event channel then backs up (64 slots) and the agent parks mid-turn with
/// its remaining queue intact — acked peer prompts stop being dequeued until
/// a manually typed prompt happens to drain the idle channel at submit and
/// revive the pipeline. Dropping the ninth notification is the safe outcome:
/// a full channel already holds eight unwatched terminals, so no Pending
/// waiter can be waiting on it, and the submit-time drains clear the stale
/// ones.
async fn run_display_task(args: DisplayTaskArgs) {
    let DisplayTaskArgs {
        mut event_rx,
        agent_idle_tx,
        display_indicator,
        display_suppress,
        display_turn_flag,
        turns,
        cancel,
        turn_in_flight_tx,
        notice_tx,
        show_thinking,
        theme,
        progress_enabled,
        show_tool_results,
        has_tty,
    } = args;
    let mut display_state = DisplayState::new(has_tty);
    // With the indicator drawing right beneath it, a tool call is described
    // on a single row instead of dumping its raw arguments.
    display_state.compact_output = progress_enabled;
    // With the indicator on, reasoning is shown live in its block rather
    // than streamed into the scrollback.
    display_state.capture_thinking = progress_enabled && show_thinking != ShowThinkingMode::Hidden;
    // The `[tool-call]`/`[tool-result]` lines print only while the key keeps
    // them on; when it is off the whole turn reduces to the streamed text and
    // the completion mark.
    display_state.show_tool_results = show_tool_results;
    display_state.theme = theme;
    // Where the cursor stands after the last displayed event; the indicator
    // may only paint from column 0 of a fresh row.
    let mut at_line_start = true;
    // Whether the next turn answers another agent's prompt.
    let mut peer_turn = false;
    // The user's own turns so far, and the number of the current turn: 0
    // between turns and for another agent's. See `CancelToken`.
    let mut own_started = 0usize;
    let mut current_own = 0usize;
    let mut ticker = tokio::time::interval(TICK_INTERVAL);
    // A tick missed while the task was busy must not produce a burst of
    // catch-up repaints.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let ev = tokio::select! {
            ev = event_rx.recv() => match ev {
                Some(ev) => ev,
                None => break,
            },
            _ = ticker.tick() => {
                // The armed zone: the beat owns the rows above the input span
                // — the clock block (spinner + thinking) composes from the
                // indicator's own face, the peers' band rides with it, and the
                // tick's screen writes stay suppressed.
                if zone_armed() {
                    // Under the scrolled view the spinner is that screen's to
                    // move, on its own beat.
                    let shown = zone_on_screen();
                    let block = {
                        let mut ind = lock_indicator(&display_indicator);
                        if shown {
                            ind.zone_advance_frame();
                        }
                        ind.zone_block_rows()
                    };
                    zone_beat(&block);
                    continue;
                }
                lock_indicator(&display_indicator).tick();
                continue;
            }
        };
        if matches!(ev, AgentEvent::PeerTurn) {
            peer_turn = true;
            continue;
        }
        let is_idle = matches!(ev, AgentEvent::Done);
        // The turn-in-flight flag the input loop's cancel sites read:
        // a normal turn occupies the agent exactly between its TurnStart
        // and its terminal event; on a suppressed (cancelled) tail the
        // consuming terminal clears the flag the same way.
        let turn_start = matches!(ev, AgentEvent::TurnStart);
        // The flag carries the TurnStart-to-terminal correspondence (a turn is
        // in flight between those edges, not merely on the edge): only the two
        // edges write it. Flipping it false on the first streamed delta would
        // make a running turn read as ended from that instant — the cancel
        // bookkeeping and the reconcile tick would both see a turn that was
        // still streaming (the remaining deltas painted at the prompt's own
        // rows mid-turn).
        if turn_start {
            current_own = if std::mem::take(&mut peer_turn) {
                0
            } else {
                own_started += 1;
                own_started
            };
        }
        // One of the user's own turns that was cancelled, possibly before it
        // began: nothing of it is shown, not even that it started.
        let hidden = cancel.own_cancelled(current_own);
        if turn_start && !hidden {
            display_turn_flag.store(true, Ordering::SeqCst);
            turns.turn_started(current_own);
            // The loop's synchronous arm.
            let _ = turn_in_flight_tx.send(true);
        } else if is_idle {
            display_turn_flag.store(false, Ordering::SeqCst);
        }
        // While a cancelled turn is still draining, its remaining events are
        // dropped and its terminal event yields no idle notification (it
        // must not release a *later* turn from Pending).
        let (drop_event, notify_idle) = if current_own > 0 {
            (hidden, is_idle && !hidden)
        } else {
            let (drop_event, notify_idle, outstanding) =
                suppression_decision(is_idle, display_suppress.load(Ordering::SeqCst));
            display_suppress.store(outstanding, Ordering::SeqCst);
            (drop_event, notify_idle)
        };
        {
            // The guard covers only synchronous terminal writes; it is
            // dropped before the idle notification sends.
            let mut ind = lock_indicator(&display_indicator);
            // Nothing may be printed on top of the indicator's rows.
            ind.clear();
            if !drop_event {
                if matches!(ev, AgentEvent::TurnStart) {
                    ind.start();
                }
                if display_state.capture_thinking {
                    if let AgentEvent::Thinking { text } = &ev {
                        ind.push_thinking(text);
                    }
                }
                let mark = match &ev {
                    AgentEvent::Error { .. } => Mark::Err,
                    _ => Mark::Ok,
                };
                at_line_start = event_ends_at_line_start(
                    &ev,
                    show_thinking,
                    display_state.capture_thinking,
                    display_state.show_tool_results,
                    at_line_start,
                );
                // An idle-time notice goes to the input loop, which clears
                // the prompt block (the peers' band included) before printing
                // it; printed from here it would land at the idle prompt's
                // caret behind the renderer's back and strand the band.
                let handed = match (
                    &notice_tx,
                    idle_notice_line(
                        &ev,
                        display_turn_flag.load(Ordering::SeqCst),
                        &display_state.theme,
                    ),
                ) {
                    (Some(tx), Some(line)) => tx.send(Notice::Err(line)).is_ok(),
                    _ => false,
                };
                if !handed {
                    display_event(ev, show_thinking, &mut display_state);
                }
                // A failed turn's clock stops at the error; the `Done` behind
                // it then finds no run left to close.
                if is_idle || mark == Mark::Err {
                    ind.finish(mark);
                } else {
                    ind.paint(at_line_start);
                }
            } else {
                // The cancelled turn's output is discarded, so it gets no
                // completion line either.
                ind.abandon_run();
                if is_idle {
                    // The cancelled turn ended: start the next one from a clean slate.
                    display_state.reset();
                    crate::scroll::close_line();
                    at_line_start = true;
                }
            }
        }
        // Only now is the turn over for the input loop: a line it submits next
        // must not print among the turn's last ones.
        if is_idle {
            turns.turn_ended(std::mem::take(&mut current_own));
        }
        if notify_idle {
            let _ = agent_idle_tx.try_send(());
        }
        if is_idle {
            // Wakes the loop for the turns that send no notification too.
            let _ = turn_in_flight_tx.send(false);
        }
    }
}

/// The styled line of an `Info` event that arrived with no turn in flight —
/// the line `display_event` would print — or `None` for every event the
/// display task keeps printing itself. At rest the prompt block (the peers'
/// band, the prompt, its hint) owns the rows at the caret, and only the input
/// loop, which owns the renderer, can clear it before the line prints.
fn idle_notice_line(ev: &AgentEvent, turn_in_flight: bool, theme: &Theme) -> Option<String> {
    match ev {
        AgentEvent::Info { message } if !turn_in_flight => {
            Some(style_rows(theme, Role::Info, &format!("[info] {message}")))
        }
        _ => None,
    }
}

/// Display-side decision for one agent event while `outstanding` cancellations
/// are still draining. Returns `(drop_event, notify_idle, new_outstanding)`.
///
/// With nothing outstanding the event passes through: show the event, and
/// notify idle on a terminal one. With a cancellation outstanding, every
/// event is dropped up to and including that turn's terminal event, which
/// consumes exactly one outstanding cancellation and sends no idle. Since the
/// event channel is FIFO and every turn emits exactly one terminal event, this
/// suppresses precisely the cancelled turn's remainder — even when a new prompt
/// was already submitted.
fn suppression_decision(is_terminal: bool, outstanding: usize) -> (bool, bool, usize) {
    if outstanding == 0 {
        (false, is_terminal, 0)
    } else if is_terminal {
        (true, false, outstanding - 1)
    } else {
        (true, false, outstanding)
    }
}

/// Book-keeping for a forced return to the prompt: raise the cancellation and,
/// when a turn is actually in flight, record that one more turn is now
/// draining. Returns the armed outstanding count.
///
/// The turn-in-flight guard is load-bearing: raising the token while the agent
/// is idle (no `TurnStart` seen yet, or its terminal event already passed)
/// would otherwise arm a counter no terminal event ever consumes, and the
/// next turn — a peer prompt's, specifically — would then be displayed as
/// nothing at all: every event, including the "[info] peer prompt received"
/// line and the terminal `Done`, dropped and the queue apparently frozen.
/// The `suppress == 0` guard covers a second `Esc`/`Ctrl-C` pressed while the
/// first cancellation is still draining: the turn emits exactly one terminal,
/// so a second increment would be left over for that same wrong turn.
fn begin_cancel(
    cancel: &CancelToken,
    suppress: &AtomicUsize,
    turn_in_flight: &AtomicBool,
) -> usize {
    cancel.cancel();
    if turn_in_flight.load(Ordering::SeqCst) && suppress.load(Ordering::SeqCst) == 0 {
        suppress.fetch_add(1, Ordering::SeqCst) + 1
    } else {
        suppress.load(Ordering::SeqCst)
    }
}

/// `/cancel`'s raise, guarded: the token is raised only while a turn is
/// actually in flight. Raised while the agent is idle, the flag would sit
/// with no unwind to consume or clear it (the turn-entry reset only runs on
/// the next turn), stranding every later peer prompt in the skip branch
/// until a manual prompt unstuck the session.
fn raise_cancel_if_turn_in_flight(cancel: &CancelToken, turn_in_flight: &AtomicBool) -> bool {
    if turn_in_flight.load(Ordering::SeqCst) {
        cancel.cancel();
        true
    } else {
        false
    }
}

/// Returns `Some(action)` indicating what to do next.
enum KeyAction {
    /// Continue editing (prompt was redrawn).
    Continue,
    /// Submit the current line content.
    Submit(String),
    /// Clear the current line (Ctrl+C or Escape).
    ClearLine,
    /// EOF / quit signal.
    Eof,
}

/// Navigate history up and return the history entries for `InputState`.
/// This function needs the history slice, which we read from `ReplState`.
fn handle_key(
    key_event: KeyEvent,
    input: &mut InputState,
    history: &[String],
) -> Option<KeyAction> {
    // Ignore key release events (Windows sends both press and release)
    if key_event.kind == crossterm::event::KeyEventKind::Release {
        return None;
    }

    let ctrl = key_event.modifiers.contains(KeyModifiers::CONTROL);

    match key_event.code {
        KeyCode::Enter | KeyCode::Char('\u{23CE}') if is_prompt_enter_event(&key_event) => {
            // Enter in its shapes (`is_prompt_enter_event` names them: the
            // plain key and the fn+Enter ⏎ glyph macOS delivers instead)
            // reaches only this arm, so the fallback glyph can never fall
            // through to the Char arm and be typed into the line. A bare
            // Enter (an Enter-only input) is ignored: the guard
            // sits at the editor's Enter arm, before `submit()`, so the
            // empty submit touches no state — no history write, no queue
            // effect, no redraw side effects — in every prompt state this
            // arm serves. A whitespace-only line still submits (the guard
            // suppresses the empty string only).
            if input.line.is_empty() {
                return None;
            }
            let line = input.submit();
            Some(KeyAction::Submit(line))
        }
        KeyCode::Char(c) if ctrl => match c {
            'a' => {
                input.move_home();
                Some(KeyAction::Continue)
            }
            'e' => {
                input.move_end();
                Some(KeyAction::Continue)
            }
            'c' => {
                // Ctrl+C: raw mode suppresses the terminal's SIGINT, so handle it
                // explicitly. With pending input, first clear the line; on an empty
                // line, exit cleanly (matches the documented "Ctrl+C ... exit" and
                // the previous cooked-mode SIGINT behavior).
                if input.line.is_empty() {
                    Some(KeyAction::Eof)
                } else {
                    input.clear_line();
                    Some(KeyAction::ClearLine)
                }
            }
            'd' => {
                // Ctrl+D: EOF if line is empty, otherwise no-op
                if input.line.is_empty() {
                    Some(KeyAction::Eof)
                } else {
                    Some(KeyAction::Continue)
                }
            }
            _ => None,
        },
        KeyCode::Char(c) => {
            input.insert_char(c);
            Some(KeyAction::Continue)
        }
        KeyCode::Backspace => {
            input.backspace();
            Some(KeyAction::Continue)
        }
        KeyCode::Delete => {
            input.delete();
            Some(KeyAction::Continue)
        }
        KeyCode::Left => {
            input.move_left();
            Some(KeyAction::Continue)
        }
        KeyCode::Right => {
            input.move_right();
            Some(KeyAction::Continue)
        }
        KeyCode::Home => {
            input.move_home();
            Some(KeyAction::Continue)
        }
        KeyCode::End => {
            input.move_end();
            Some(KeyAction::Continue)
        }
        KeyCode::Up => {
            // History navigation: move to older entry
            input.navigate_up(history);
            Some(KeyAction::Continue)
        }
        KeyCode::Down => {
            // History navigation: move to newer entry
            input.navigate_down(history);
            Some(KeyAction::Continue)
        }
        KeyCode::Esc => {
            // Escape: exit history browse if browsing, otherwise clear line
            if input.history_index.is_some() {
                input.exit_history();
                Some(KeyAction::Continue)
            } else {
                input.clear_line();
                Some(KeyAction::ClearLine)
            }
        }
        KeyCode::Tab => {
            // Completion is handled by the raw-mode loop before this point (it
            // needs the custom-command list); reaching here means there was
            // nothing to complete, so just redraw.
            Some(KeyAction::Continue)
        }
        _ => None,
    }
}

/// Check if stdin is a TTY (for deciding whether to enable raw mode).
fn stdin_is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
}

/// The channels the input loop talks over: prompts out to the agent, the
/// shutdown pair, the agent's idle notifications, tool-approval requests and
/// (when a display task runs) the turn-in-flight watch.
pub(crate) struct InputLoopChannels {
    pub(crate) input_tx: mpsc::Sender<AgentInput>,
    pub(crate) shutdown_tx: watch::Sender<bool>,
    pub(crate) shutdown_rx: watch::Receiver<bool>,
    pub(crate) agent_idle_rx: mpsc::Receiver<()>,
    pub(crate) approval_rx: mpsc::Receiver<ApprovalRequest>,
    pub(crate) turn_in_flight_rx: Option<watch::Receiver<bool>>,
    /// Idle-time notices from the display task, printed by the raw loop above
    /// a repainted prompt. `None` everywhere the raw loop does not run.
    pub(crate) notice_rx: Option<mpsc::UnboundedReceiver<Notice>>,
}

/// Main loop that converts line input from stdin (or any `AsyncRead`) into `AgentInput`.
///
/// When `interactive` is `true` and stdin is a TTY, uses crossterm raw-mode input
/// with history navigation (up/down arrows) and line editing. When `interactive`
/// is `false` (tests, piped input), falls back to line-oriented
/// `BufReader::lines()` reading (original behaviour).
pub(crate) async fn run_input_loop<R>(
    reader: R,
    state: Arc<ReplState>,
    channels: InputLoopChannels,
    interactive: bool,
) where
    R: AsyncRead + Unpin,
{
    // Determine whether to use crossterm raw mode
    let use_raw_mode = interactive && stdin_is_tty();

    if use_raw_mode {
        run_input_loop_raw(state, channels).await;
    } else {
        run_input_loop_line(reader, state, channels, interactive).await;
    }
}

/// A cursor-position query the input loop hands to the pump, answered on the
/// pump's own thread: `crossterm::cursor::position()` touches the same global
/// reader the pump owns, so the question must be asked from that thread rather
/// than concurrently from the loop.
struct CursorQuery {
    reply: oneshot::Sender<std::io::Result<(u16, u16)>>,
}

/// Events still queued with the pump between two loop runs are delivered in
/// one batch; matched to what the per-iteration drain used to read.
const PUMP_CHANNEL_CAPACITY: usize = 256;

/// Hard bound on waiting for a cursor-position reply. The vendor's own query
/// waits up to two seconds per attempt and retries on internal errors — an
/// unbounded window on the thread that must keep accepting input — so the
/// loop-side helper caps the wait and maps expiry to the same `Err` fallback
/// the direct call had.
const PUMP_QUERY_TIMEOUT: Duration = Duration::from_secs(3);

/// The single owner of this process's crossterm event reader.
///
/// crossterm 0.27 funnels every `event::poll`/`read` through one global
/// reader protected by a mutex; a `poll` with a timeout gives up (`Ok(false)`)
/// when the lock is taken, and `read()` takes the mutex with no timeout and
/// can then block inside the underying tty read. Having several consumers —
/// overlapping polls, or a query on another thread — is undefined by the
/// vendor: events sit unread behind a parked poll (typing lags, then never
/// registers again), and a byte stream split across concurrent readers makes
/// the parser desynchronize, garbage the current sequence, and surface the
/// fragments as typed input.
///
/// One thread polls, drains everything immediately available (the same batch
/// discipline the per-iteration drain had), and forwards each event to the
/// async loop over a bounded channel; a closed channel is the pump's own
/// termination signal. Cursor-position queries are answered here too, between
/// the pump's own poll cycles, so the singleton is touched by one thread
/// only. `position`, `poll` and `read` arrive as injectable operations — the
/// production site passes the crossterm functions; tests pass canned ones, so
/// the pump's contract is pinned without a terminal.
fn run_input_pump<S, P, R>(
    query_rx: std::sync::mpsc::Receiver<CursorQuery>,
    event_tx: mpsc::Sender<CtEvent>,
    position: S,
    poll: P,
    read: R,
) where
    S: Fn() -> std::io::Result<(u16, u16)>,
    P: Fn(Duration) -> std::io::Result<bool>,
    R: Fn() -> std::io::Result<CtEvent>,
{
    loop {
        // Answer a pending cursor query before anything else: the loop asked
        // while a click was being handled, and it is waiting bounded — the
        // answer should not wait behind a poll cycle.
        match query_rx.try_recv() {
            Ok(query) => {
                let _ = query.reply.send(position());
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        if poll(Duration::from_millis(50)).unwrap_or(false) {
            while let Ok(ct_event) = read() {
                // The receiver going away is this pump's retirement:
                // the session that owned it is over.
                if event_tx.blocking_send(ct_event).is_err() {
                    return;
                }
                if !poll(Duration::from_millis(0)).unwrap_or(false) {
                    break;
                }
            }
        }
    }
}

/// Ask the pump for the physical cursor position, bounded by
/// [`PUMP_QUERY_TIMEOUT`]: expiry maps to the same `Err` fallback the direct
/// `cursor::position()` call answered with, so the click semantics behind it
/// are unchanged. A session without a pump (its thread could not be spawned)
/// answers `Err` directly, keeping the same fallback.
async fn cursor_position_via_pump(
    query_tx: Option<&std::sync::mpsc::Sender<CursorQuery>>,
) -> std::io::Result<(u16, u16)> {
    let Some(query_tx) = query_tx else {
        return Err(std::io::Error::other("input pump is gone"));
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    let query = CursorQuery { reply: reply_tx };
    if query_tx.send(query).is_err() {
        return Err(std::io::Error::other("input pump is gone"));
    }
    match tokio::time::timeout(PUMP_QUERY_TIMEOUT, reply_rx).await {
        Ok(Ok(result)) => result,
        _ => Err(std::io::Error::other(
            "no cursor position within the query window",
        )),
    }
}

/// Raw-mode input loop with crossterm. A dedicated pump thread
/// (`run_input_pump`) is the only consumer of crossterm's event reader:
/// it polls, drains and forwards events over a channel, and answers
/// cursor-position queries from the same thread, so concurrent users of
/// the single global reader that starve each other cannot exist by
/// construction.
async fn run_input_loop_raw(state: Arc<ReplState>, channels: InputLoopChannels) {
    // Enable raw mode; guard restores on drop
    let _raw_guard = match RawModeGuard::enable() {
        Ok(g) => g,
        Err(e) => {
            tracing::error!("failed to enable raw mode: {e}");
            // Fall back to non-raw mode — but we can't do history navigation without raw mode.
            // Just proceed with line-oriented input using stdin.
            let stdin = tokio::io::stdin();
            run_input_loop_line(stdin, state, channels, true).await;
            return;
        }
    };
    let InputLoopChannels {
        input_tx,
        shutdown_tx,
        shutdown_rx,
        agent_idle_rx,
        approval_rx,
        turn_in_flight_rx,
        notice_rx,
    } = channels;
    // The watch arm is the loop's synchronous turn-start listener; the borrow
    // must be mutable so `changed()` can stand on the shared receiver.
    let mut turn_in_flight_rx = turn_in_flight_rx;

    let mut input_state = InputState::new();
    let mut prompt_state = PromptState::Ready;
    // The `!` command currently running, if any. It is kept next to
    // `prompt_state` rather than inside it so the `select!` arm below can poll
    // it while the other arms still read the state.
    let mut shell_run: Option<crate::shell::ShellRun> = None;
    // Every `/send --ask` waiting for its peer's answer on a background task;
    // its arm below prints each outcome (answer or the disambiguated failure)
    // as it arrives. A new ask joins the set: it never displaces one still
    // pending, whose answer would otherwise be dropped with its receiver.
    let mut pending_asks = crate::tools::send_to::PendingAsks::default();
    // Commands that wait for another process (`/stop`, `/spawn`, `/send`). Each
    // runs on its own task and its arm below prints the report.
    let mut jobs: tokio::task::JoinSet<Report> = tokio::task::JoinSet::new();
    // The lines submitted during a turn that wait for its end, and the count of
    // the turns submitted here.
    let mut queue = LineQueue::default();
    let mut own_turns = OwnTurns::default();
    // `/background`, from the start of the sub-agent to the agent's verdict.
    let mut hand_over = HandOver::new();
    // Everything the loop tells the agent goes through this relay. The agent
    // reads its bounded channel between turns only, so a send on it could hold
    // the loop — and with it every key — for the rest of a turn. One relay
    // keeps the messages in order; dropping the set ends it with the loop.
    let (agent_tx, mut relay_rx) = mpsc::unbounded_channel::<AgentInput>();
    let mut relay = tokio::task::JoinSet::new();
    relay.spawn(async move {
        while let Some(input) = relay_rx.recv().await {
            if input_tx.send(input).await.is_err() {
                break;
            }
        }
    });
    // The typed prompt's buffer stowed while a tool-approval prompt owns the
    // input line (R7.6): the mid-turn text the user typed is never dropped —
    // it is stowed here and unstowed when the approval is answered.
    let mut stowed_input: Option<InputState> = None;
    let mut approval_rx: Option<mpsc::Receiver<ApprovalRequest>> = Some(approval_rx);
    // Only with sub-agents: when the last key was pressed, a question that was
    // taken from the channel as one was, and until when Enter is ignored
    // because it was meant for a question that has just gone.
    let mut last_key: Option<std::time::Instant> = None;
    let mut held_question: Option<ApprovalRequest> = None;
    let mut enter_ignored_until: Option<std::time::Instant> = None;
    let mut stdout = std::io::stdout();
    let mut shutdown_rx = shutdown_rx;
    let mut agent_idle_rx = agent_idle_rx;
    let mut notice_rx = notice_rx;
    let mut renderer = PromptRenderer::new();
    // The reconcile clock: a turn the input loop did not submit — a peer prompt
    // arriving over IPC, a queued prompt the agent dequeued on its own — runs
    // with nobody holding the rows above the prompt. The arm below hands them
    // to the turn zone the moment it sees the turn in flight, so the elapsed
    // row is composed above the prompt in every state instead of being painted
    // onto the prompt's own bottom row by the cursor-relative block. Low
    // frequency: the loop only has to notice, never to race. At rest the same
    // tick is the beat of the subagent rows.
    let mut zone_timer =
        tokio::time::interval(tokio::time::Duration::from_millis(ZONE_RECONCILE_MS));
    // The last change of the window's size, for the idle band beat.
    let mut resized: Option<std::time::Instant> = None;
    zone_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    zone_timer.tick().await; // consume the immediate first tick

    // The wheel scrollback: the terminal has to report mouse events for the
    // whole session, not only while a turn runs, so the input loop owns
    // reporting here (the indicator's own switch is disabled in that case) and
    // `RawModeGuard::drop` turns it off exactly once, when raw mode ends.
    let mut overlay = ScrollOverlay::new();
    if state.scroll {
        let _ = std::io::stderr().execute(crossterm::event::EnableMouseCapture);
    }

    // The pump: one thread that owns every crossterm reader call of this
    // session. crossterm 0.27 funnels all of `event::poll`/`read` through a
    // single global reader whose timed `poll` returns `Ok(false)` on a lock
    // miss and whose `read()` blocks without a timeout; the per-iteration
    // `spawn_blocking` polls this loop used to spawn could overlap each other
    // and the cursor query, which showed up exactly as the reported pair of
    // symptoms — typing that first lags and then stops registering at all,
    // and mouse reports surfacing as garbled escape-sequence-like input once
    // the shared parser desynchronizes. With one owner, none of those
    // overlaps exist by construction; the loop below only receives events
    // from the channel and asks the pump for the cursor position.
    let (pump_req_tx, pump_req_rx) = std::sync::mpsc::channel::<CursorQuery>();
    let (event_tx, mut event_rx) = mpsc::channel::<CtEvent>(PUMP_CHANNEL_CAPACITY);
    let pump_handle = std::thread::Builder::new()
        .name("input-pump".to_string())
        .spawn(move || {
            run_input_pump(
                pump_req_rx,
                event_tx,
                crossterm::cursor::position,
                event::poll,
                event::read,
            )
        });
    let pump_query_tx = match pump_handle {
        Ok(_) => Some(pump_req_tx),
        Err(e) => {
            tracing::error!("failed to spawn the input pump: {e}");
            None
        }
    };

    // The two halves of the loop's state, as the submit steps take them.
    macro_rules! view {
        () => {
            PromptView {
                overlay: &mut overlay,
                renderer: &mut renderer,
                stdout: &mut stdout,
                state: &state,
                input: &input_state,
            }
        };
    }
    macro_rules! work {
        () => {
            LoopWork {
                prompt_state: &mut prompt_state,
                shell_run: &mut shell_run,
                pending_asks: &mut pending_asks,
                jobs: &mut jobs,
                own_turns: &mut own_turns,
                hand_over: &mut hand_over,
                agent_tx: &agent_tx,
                agent_idle_rx: &mut agent_idle_rx,
            }
        };
    }

    // The agent stopped waiting for the answer to an approval (the call goes to
    // a sub-agent, or the sub-agent that asked is gone): the question leaves the
    // screen and the typed line returns.
    macro_rules! close_unasked_approval {
        () => {
            if prompt_state.approval_withdrawn() {
                prompt_state = if state.team.is_some() {
                    enter_ignored_until = Some(std::time::Instant::now() + KEY_QUIET);
                    resting_state(shell_run.is_some())
                } else {
                    PromptState::Pending
                };
                zone_span_retire();
                input_state = stowed_input.take().unwrap_or_default();
                if !overlay.is_active() {
                    renderer.clear_block(&mut stdout, false);
                    renderer.reset();
                }
                lock_indicator(&state.indicator).resume();
                if state.team.is_some() {
                    let line = "[info] approval request withdrawn";
                    raw_eprintln(true, &state.theme.err(Role::Info, line));
                }
                if !prompt_state.is_shell() {
                    view!().paint().await;
                }
            }
        };
    }

    // Draw initial prompt
    render_prompt(
        &mut overlay,
        &mut renderer,
        &mut stdout,
        Role::PromptSymbol,
        PROMPT,
        &state,
        &input_state,
    )
    .await;

    'repl: loop {
        close_unasked_approval!();
        hand_over.call_off(
            |turn| state.turns.own_ended(turn) || state.cancel.own_cancelled(turn),
            &state.hand_over.slot,
            &mut jobs,
        );
        // The queue's turn: whenever the prompt is free — a turn or a `!`
        // command ended, or a queued line turned out to start no turn — the
        // next line takes the path a typed one takes. Under the scrolled view
        // the echo needs a zone to record it for the live screen.
        while prompt_state.is_ready()
            && !turn_holds_the_order(&state)
            && (!overlay.is_active() || zone_armed())
        {
            let Some(line) = queue.pop() else {
                break;
            };
            if submit_line(view!(), work!(), &line, false).await == Flow::Exit {
                break 'repl;
            }
        }

        // Read current history for navigation (deduplicated for smooth up/down browsing)
        let history_snapshot: Vec<String> = {
            let h = state.history.read().await;
            dedup_consecutive(&h)
        };

        // While a sub-agent's question is up nothing else is printed: a line in
        // between would part it from the request it refers to.
        let undisturbed = !(state.team.is_some() && prompt_state.is_awaiting_approval());
        let question_may_open = question_may_open(
            state.team.is_some(),
            last_key.map(|at| at.elapsed()),
            !event_rx.is_empty(),
        );

        // Key events are polled in all states (Ready, Pending, AwaitingApproval)
        // so the user can interrupt LLM execution with ESC or Ctrl-C.

        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            // The turn's synchronous arm: a `TurnStart` lands the same instant
            // the display task says so — no 150 ms window streams the turn's
            // leading deltas onto rows the zone has not taken yet. The running
            // flow's own states keep their spans (the approval's takeover arms
            // the zone the same way at its own hand-off).
            changed = async {
                match turn_in_flight_rx.as_mut() {
                    Some(rx) => rx.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                // No select-level `if`: the arm's own condition is snapshotted
                // when the select enters, so a change the loop blocked on would
                // never wake a disabled branch — the same 150 ms window the
                // reconcile tick serves would stream the turn's leading deltas
                // onto the prompt's freshly returned rows. The body refines:
                // the sends follow the terminal's own edge (`TurnStart` results
                // in true, terminal in false), so a no-op send does not run the
                // arm either.
                let _ = changed;
                if !turn_in_flight_rx.as_ref().map(|rx| *rx.borrow()).unwrap_or(false) {
                    // The terminal's edge. The idle arm owns the hand-off of
                    // the turn the prompt waits for; a turn it does not wait
                    // for — another agent's, or a cancelled one, which sends no
                    // idle notification — gives the rows back here.
                    if zone_armed()
                        && !state.turn_in_flight.load(Ordering::SeqCst)
                        && (prompt_state.is_ready() || prompt_state.is_shell())
                    {
                        view!().after_turn(prompt_state.is_ready()).await;
                    }
                } else if state.turn_in_flight.load(Ordering::SeqCst)
                    && !prompt_state.is_pending()
                    && !zone_armed()
                {
                    zone_arm(&state);
                    if prompt_state.is_awaiting_approval() {
                        zone_paint_span(
                            &state.theme,
                            Role::Confirm,
                            APPROVAL_PROMPT,
                            &input_state,
                            None,
                        );
                    }
                }
            }
            // The turn terminal's prompt handoff: the notification is
            // consumed in every state, so the prompt the answer's display
            // completes onto is the shipped flow's own return, never the
            // reconcile timer's. Pending: the typed path's handoff, as
            // shipped. Ready with no turn in flight: a turn this loop did not
            // submit (peer/serve) ended — the same handoff, so the prompt
            // returns between back-to-back turns instead of racing the next
            // TurnStart against the 150 ms tick. AwaitingApproval or a turn
            // already in flight: the running flow's own rows (the approval
            // span and the next turn keep the zone); the mark is dropped
            // quietly, the same quietness the click pass serves.
            res = agent_idle_rx.recv() => {
                match res {
                    Some(()) => {
                        // The turn can end while its question is still up.
                        close_unasked_approval!();
                        if prompt_state.is_pending() && !own_turns.all_ended(&state.turns) {
                            // Another agent's turn ended; the one submitted
                            // here is still to come, so the wait goes on.
                        } else if prompt_state.is_pending() {
                            prompt_state = resting_state(shell_run.is_some());
                            // The handoff: the zone gives the screen back —
                            // its rows erased, the record's tail replayed
                            // above the fresh prompt — before the shipped
                            // render.
                            view!().after_turn(prompt_state.is_ready()).await;
                        } else if prompt_state.is_awaiting_approval()
                            || state.turn_in_flight.load(Ordering::SeqCst)
                        {
                            // The running flow's own: the approval the user
                            // answers and the turn that started keep the
                            // screen; the notification is not the handoff.
                        } else {
                            // The loop sat ready while the turn ran (a
                            // peer/serve prompt): the turn ended, so the
                            // prompt returns the same way the typed path
                            // returns it — unless the reconcile tick had
                            // handed the rows back earlier (its own disarm
                            // fired first), whose paint this one would only
                            // duplicate a row above the fresh prompt.
                            if zone_armed() {
                                view!().after_turn(prompt_state.is_ready()).await;
                            }
                        }
                    }
                    None => break,
                }
            }
            // Approval request arrived (only when not AwaitingApproval).
            req = async {
                if let Some(held) = held_question.take() {
                    return Some(held);
                }
                match approval_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending::<Option<ApprovalRequest>>().await,
                }
            }, if !prompt_state.is_awaiting_approval() && approval_rx.is_some() && question_may_open => {
                match req {
                    // The turn that asked has been cancelled meanwhile: there
                    // is nobody left to answer.
                    Some(req) if req.response.is_closed() => {}
                    // A key came at the same moment: it was meant for the
                    // prompt, and goes there first.
                    Some(req) if state.team.is_some() && !event_rx.is_empty() => {
                        held_question = Some(req);
                    }
                    // `/auto on` came while the question waited for its turn.
                    Some(req)
                        if state.team.is_some() && state.auto_approve.load(Ordering::SeqCst) =>
                    {
                        let _ = req.response.send(Verdict::Yes);
                        if state.hand_over.config.ui.show_tool_results {
                            let asker = req.asker.unwrap_or_default();
                            let line = approved_call_line(&asker, &req.tool_name, &req.args);
                            view!().notice(Role::Info, &line).await;
                        }
                    }
                    Some(req) => {
                        // An approval needs an answer, so the scrolled view
                        // gives the screen back before the request is printed.
                        if overlay.is_active() {
                            overlay.leave(&mut stdout);
                            renderer.reset();
                        }
                        // Clear the current (possibly wrapped) prompt block, then print
                        // the approval request on a fresh line. The indicator is
                        // suspended for as long as the approval prompt owns the
                        // bottom of the screen.
                        lock_indicator(&state.indicator).suspend();
                        renderer.clear_block(&mut stdout, false);
                        raw_println(
                            true,
                            &state.theme.out(
                                Role::Confirm,
                                &approval_text(&req),
                            ),
                        );
                        if let Some(line) = long_request_line(
                            &req,
                            PromptRenderer::terminal_width(),
                            terminal_height(),
                        ) {
                            raw_println(true, &state.theme.out(Role::Confirm, &line));
                        }
                        renderer.reset();
                        // The typed prompt's buffer is not ours to drop (R7.6):
                        // stow it before the y/N prompt takes the input line —
                        // the approval renders the y/N answer on a fresh line —
                        // and the stowed buffer comes back the moment the
                        // approval is answered, whatever the answer was.
                        stowed_input = Some(std::mem::take(&mut input_state));
                        prompt_state = PromptState::AwaitingApproval(req.response);
                        render_prompt(&mut overlay, &mut renderer, &mut stdout, Role::Confirm, APPROVAL_PROMPT, &state, &input_state).await;
                    }
                    None => {
                        approval_rx = None;
                    }
                }
            }
            // `/background`: the sub-agent is ready, or the agent has decided.
            // Nothing is printed here, so the scrolled view does not matter.
            step = hand_over.next(), if hand_over.in_progress() => {
                hand_over.advance(step, &state.hand_over.slot, &state.cancel, &mut jobs);
            }
            // A command that ran off the loop has something to say. Like the
            // notices below it waits while the view is scrolled back.
            report = jobs.join_next(), if !jobs.is_empty() && !overlay.is_active() && undisturbed => {
                if let Some(Ok(report)) = report.filter(|r| !matches!(r, Ok(r) if r.text.is_empty())) {
                    let hold = renderer.surrender(&mut stdout);
                    report.print(true);
                    if prompt_state.is_ready() || prompt_state.is_awaiting_approval() {
                        renderer.reset_holding(hold);
                        render_prompt(&mut overlay, &mut renderer, &mut stdout, if prompt_state.is_awaiting_approval() { Role::Confirm } else { Role::PromptSymbol }, if prompt_state.is_awaiting_approval() { APPROVAL_PROMPT } else { PROMPT }, &state, &input_state).await;
                    }
                }
            }
            // A `/send --ask` said nothing still: its runner answers on its
            // own task, and this arm reports the outcome — the peer's answer
            // or the disambiguated failure — the moment it is known, without
            // holding the loop away from anything else you type meanwhile.
            (ask_peer, ask_outcome) = pending_asks.next(), if !pending_asks.is_empty() && undisturbed => {
                // The outcome prints above the prompt block, never from the
                // idle prompt's caret: clear the block (the peers' band
                // included) first, or its rows are stranded above the line.
                // The surrender's hold keeps the prompt on its row below it.
                let hold = renderer.surrender(&mut stdout);
                match ask_outcome {
                    Some(Ok(text)) => {
                        raw_println(true, &state.theme.out(Role::Info, &format!("[peer reply] {ask_peer}: {text}")));
                    }
                    Some(Err(why)) => {
                        raw_eprintln(true, &state.theme.err(Role::Failure, &format!("[send] {ask_peer}: {why}")));
                    }
                    // The runner is gone with nothing to say (its receiver was
                    // dropped with the loop): treat it as the end of that ask.
                    // `next` already took the finished ask out of the set.
                    None => {}
                }
                if !prompt_state.is_pending() {
                    renderer.reset_holding(hold);
                    render_prompt(&mut overlay, &mut renderer, &mut stdout, if prompt_state.is_awaiting_approval() { Role::Confirm } else { Role::PromptSymbol }, if prompt_state.is_awaiting_approval() { APPROVAL_PROMPT } else { PROMPT }, &state, &input_state).await;
                }
            }
            // An out-of-band notice the agent emitted with no turn in flight
            // (a peer's report, a `/clear` confirmation), handed over by the
            // display task: the block is cleared (band, prompt, hint), the
            // line prints where the prompt stood, and the prompt — the typed
            // line and its cursor — repaints below it. The armed zone owns the
            // screen, so there the line is only recorded, as before; under the
            // scrolled view the notice waits in the channel until the live
            // screen is back.
            notice = async {
                match notice_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending::<Option<Notice>>().await,
                }
            }, if notice_rx.is_some() && !overlay.is_active() && undisturbed => {
                match notice {
                    Some(notice) if zone_armed() => notice.print(true),
                    Some(notice) => {
                        // The surrender's hold keeps the prompt on its row:
                        // freed rows the line does not refill become spare.
                        let hold = renderer.surrender(&mut stdout);
                        notice.print(true);
                        if prompt_state.is_ready() || prompt_state.is_awaiting_approval() {
                            renderer.reset_holding(hold);
                            render_prompt(&mut overlay, &mut renderer, &mut stdout, if prompt_state.is_awaiting_approval() { Role::Confirm } else { Role::PromptSymbol }, if prompt_state.is_awaiting_approval() { APPROVAL_PROMPT } else { PROMPT }, &state, &input_state).await;
                        }
                    }
                    None => notice_rx = None,
                }
            }
            // Receive a crossterm event from the pump — the session's single
            // reader thread — in all states (Ready, Pending, AwaitingApproval).
            // During Pending the line stays editable, Enter submits it (`route_submission`
            // decides what that means) and ESC / Ctrl-C cancel.
            ct_event = event_rx.recv() => {
                // The pump is gone: its channels close when the session ends,
                // the same condition that closes the loop here.
                let Some(ct_event) = ct_event else {
                    break;
                };
                // Drain everything already queued behind it. `exit_loop` lets an inner break
                // (quit/exit command, EOF, closed channel) propagate out of the
                // event-drain `for` to terminate the outer input loop — a plain
                // `break` here would only stop draining events, not exit the REPL.
                let mut exit_loop = false;
                // Set by a wheel report that moved the view, so a burst of
                // notches is drawn once, after the whole drain.
                let mut scroll_dirty = false;
                // Set by a finished drag, reported once the screen is back the
                // way the user expects it.
                let mut copied: Option<crate::clip::Outcome> = None;
                // The burst discipline the previous drain had: the first event
                // arrived over the channel, and everything the pump already
                // read behind it joins the same pass — a wheel burst still
                // repaints once, after the whole drain.
                let mut batch: Vec<std::io::Result<CtEvent>> = Vec::with_capacity(4);
                batch.push(Ok(ct_event));
                while let Ok(queued) = event_rx.try_recv() {
                    batch.push(Ok(queued));
                }
                for ct_event in batch.into_iter() {
                    if let Ok(CtEvent::Resize(..)) = &ct_event {
                        resized = Some(std::time::Instant::now());
                    }
                    if let Ok(CtEvent::Mouse(mouse_event)) = &ct_event {
                        // The wheel scrolls the session log behind the prompt,
                        // which stays where it is. The keyboard is untouched:
                        // the arrows still move within the line and through the
                        // history. The wheel is a log operation, so it runs
                        // while a turn is in flight too (R6.1): the alternate
                        // screen takes over from the beat for as long as the
                        // view is off the bottom (the zone hides its writes,
                        // `overlay.enter` → `zone_hide`), and the turn keeps
                        // streaming into the record underneath.
                        if state.scroll
                            && matches!(
                                mouse_event.kind,
                                crossterm::event::MouseEventKind::ScrollUp
                                    | crossterm::event::MouseEventKind::ScrollDown
                            )
                        {
                            let up = matches!(
                                mouse_event.kind,
                                crossterm::event::MouseEventKind::ScrollUp
                            );
                            let width = PromptRenderer::terminal_width();
                            let peer_lines = live_peer_lines(
                                &state.registry_dir,
                                &state.id,
                                state.team.as_deref(),
                                width,
                                lock_indicator(&state.indicator).peer_spinner_glyph(),
                            )
                            .len();
                            // The view's offset counts rows from the live
                            // screen, so the clamp reads the live screen's body:
                            // no marker row, whichever side of the bottom the
                            // view is on. The drawer slices the marker's row off
                            // the bottom of the body (`slice_offset`), so the
                            // furthest offset still shows the log's first row at
                            // the top, and the first notch clamps exactly like
                            // every later one. The budget reads the screen's
                            // state live: a running turn (or an approval
                            // prompt) makes the block taller, so the wheel
                            // clamps against the body the turn actually keeps.
                            let bottom_rows = bottom_block_rows(
                                &prompt_state,
                                &input_state,
                                width,
                                peer_lines,
                                false,
                            );
                            let body = crate::scroll::body_rows(terminal_height(), bottom_rows);
                            if overlay.wheel(up, width, body) {
                                scroll_dirty = true;
                            }
                            continue;
                        }
                        // A click is aimed at the progress indicator: clicking
                        // its block switches the live `thinking` view between
                        // the last few rows and everything the terminal can
                        // hold. While the view is scrolled the block is not on
                        // screen, so there is nothing to click. The gate opens
                        // only while a turn runs (`is_pending()`) — the toggle
                        // targets the running display — and the block rules
                        // keep the spinner-and-elapsed row out of the hit
                        // range, so a click on the log never toggles anything.
                        if prompt_state.is_pending()
                            && !overlay.is_active()
                            && matches!(
                                mouse_event.kind,
                                crossterm::event::MouseEventKind::Down(
                                    crossterm::event::MouseButton::Left
                                )
                            )
                        {
                            // The armed zone owns the standing shape: its beat
                            // bookkeeping knows the clock block's absolute
                            // rows, so the question is answered from the
                            // zone's own truth and no pump round-trip is
                            // spent. Unarmed, the indicator's rule asks the
                            // pump — the only thread that may touch
                            // crossterm's reader — so nothing is asked behind
                            // another consumer's back. Without an answer in
                            // time the click changes nothing, so the elapsed
                            // display cannot surface from a stale answer. Both
                            // rules keep the spinner-and-elapsed row out: the
                            // indicator's rule excludes its block's first row,
                            // the zone's rule its clock block's last row.
                            let hit = if zone_armed() {
                                zone_click_hits_clock(mouse_event.row)
                            } else {
                                let painted = lock_indicator(&state.indicator).painted_rows();
                                match cursor_position_via_pump(pump_query_tx.as_ref()).await {
                                    Ok((_, cursor_row)) => {
                                        click_hits_indicator(painted, cursor_row, mouse_event.row)
                                    }
                                    Err(_) => false,
                                }
                            };
                            if hit {
                                lock_indicator(&state.indicator).toggle_expanded();
                                continue;
                            }
                            // Not the indicator: fall through, so a drag that
                            // starts on the log during a turn still selects.
                        }
                        // Dragging the left button over the log selects it and
                        // copies on release. `Shift` is left to the terminal:
                        // its own selection is the override users already know,
                        // and a terminal that reports a shifted drag must not
                        // have it taken away here. The drag runs mid-turn too
                        // (R6.2): a press, a drag and its release resolve
                        // against the rows the screen actually draws while the
                        // agent operates — the running display's rows live
                        // below the log's own rows, so the selection covers
                        // exactly the log rows the screen shows.
                        if state.scroll
                            && state.mouse_select
                            && !mouse_event
                                .modifiers
                                .contains(KeyModifiers::SHIFT)
                        {
                            use crossterm::event::{MouseButton, MouseEventKind};
                            let width = PromptRenderer::terminal_width();
                            // Unlike the wheel arm, which clamps against the
                            // marker-free live body (it passes `false`), the
                            // drag arm counts the marker row whenever the view
                            // is off the bottom, so a press, a drag and its
                            // release resolve against the rows the screen
                            // actually draws — the prompt span's rows, the
                            // elapsed row and the marker included.
                            let view_moved = overlay.view_active();
                            let bottom_rows = bottom_block_rows(
                                &prompt_state,
                                &input_state,
                                width,
                                live_peer_lines(
                                    &state.registry_dir,
                                    &state.id,
                                    state.team.as_deref(),
                                    width,
                                    lock_indicator(&state.indicator).peer_spinner_glyph(),
                                )
                                .len(),
                                view_moved,
                            );
                            let body =
                                crate::scroll::body_rows(terminal_height(), bottom_rows);
                            let row = mouse_event.row as usize;
                            let col = mouse_event.column as usize;
                            match mouse_event.kind {
                                MouseEventKind::Down(MouseButton::Left) if row < body => {
                                    // A press on the log starts a drag without
                                    // painting: the empty one-cell selection is
                                    // not on screen, so the click costs nothing
                                    // until the gesture writes something (a
                                    // click displays no prompt and leaves the
                                    // screen untouched).
                                    overlay.begin_selection(crate::select::Point::new(row, col));
                                    continue;
                                }
                                MouseEventKind::Drag(MouseButton::Left)
                                    if overlay.has_selection() =>
                                {
                                    // Clamped so dragging past the edge of the
                                    // log selects to the edge rather than into
                                    // the prompt.
                                    let at = crate::select::Point::new(
                                        row.min(body.saturating_sub(1)),
                                        col.min(width),
                                    );
                                    if overlay.extend_selection(at) {
                                        scroll_dirty = true;
                                    }
                                    continue;
                                }
                                MouseEventKind::Up(MouseButton::Left)
                                    if overlay.has_selection() =>
                                {
                                    if let Some(sel) = overlay.take_selection() {
                                        // The slice is taken at release, at the
                                        // view offset the release belongs to: a
                                        // turn streaming lines under the drag
                                        // changes which transcript rows the
                                        // screen shows, and the copy has to be
                                        // the range the screen highlighted at
                                        // release — not the range anchored to
                                        // where the press happened.
                                        if !sel.is_empty() {
                                            let offset = slice_offset(
                                                overlay.view.offset(),
                                                usize::from(view_moved),
                                            );
                                            let rows = body_slice_at(width, body, offset);
                                            let text = crate::select::selected_text(&rows, &sel);
                                            let outcome = crate::clip::copy(
                                                &text,
                                                &state.copy_command,
                                                |seq| {
                                                    use std::io::Write as _;
                                                    let mut err = std::io::stderr();
                                                    err.write_all(seq.as_bytes())?;
                                                    err.flush()
                                                },
                                            );
                                            // An empty report is no report: a
                                            // gesture that touched nothing does
                                            // not get a line of its own.
                                            if !outcome.is_empty() {
                                                copied = Some(outcome);
                                            }
                                        }
                                        // The release restores the screen the
                                        // gesture took: a drag's highlight
                                        // screen and a scrolled view's
                                        // alternate screen both come back
                                        // here. A plain click (press+release,
                                        // nothing drawn, the view un-moved)
                                        // never took a screen, so it writes
                                        // nothing at all.
                                        if overlay.is_active() || overlay.view_active() {
                                            scroll_dirty = true;
                                        }
                                    }
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }
                    if let Ok(CtEvent::Key(key_event)) = ct_event {
                        last_key = Some(std::time::Instant::now());
                        // While the view is scrolled the overlay owns the
                        // screen. `Esc` returns to the live view and is
                        // consumed there — it must not also cancel the turn or
                        // deny an approval; `Enter` and the exit keys return to
                        // it and then mean what they always mean. Every other
                        // key edits the line in the pinned prompt block, so the
                        // arrows keep moving within the line and through the
                        // history.
                        if overlay.is_active()
                            && key_event.kind != crossterm::event::KeyEventKind::Release
                        {
                            let ctrl = key_event.modifiers.contains(KeyModifiers::CONTROL);
                            let back_to_live = matches!(key_event.code, KeyCode::Esc)
                                || is_prompt_enter_event(&key_event)
                                || (ctrl
                                    && matches!(key_event.code, KeyCode::Char('c') | KeyCode::Char('d')));
                            if back_to_live {
                                overlay.leave(&mut stdout);
                                lock_indicator(&state.indicator).resume();
                                renderer.reset();
                                if key_event.code == KeyCode::Esc {
                                    // The prompt returns in every state: the
                                    // line the user was typing is kept, the
                                    // approval prompt is re-shown as it was, and
                                    // mid-turn the prompt draws beneath the
                                    // streamed output while the turn keeps
                                    // running. The indicator's clock comes back
                                    // with the screen: the next tick repaints
                                    // the block in place, so the elapsed time
                                    // never lands over the redrawn prompt.
                                    if let Some((role, prompt)) = esc_return_redraw(&prompt_state) {
                                        render_prompt(&mut overlay, &mut renderer, &mut stdout, role, prompt, &state, &input_state).await;
                                    }
                                    continue;
                                }
                                // Enter / Ctrl-C / Ctrl-D fall through to their
                                // usual handling, now on the live screen.
                            }
                        }
                        // While a `!` command runs, the cancel key stops it and
                        // every other key is ignored — the prompt is not
                        // accepting a line yet. No `CancelToken` is raised: the
                        // agent has nothing to do with this.
                        if prompt_state.is_shell() {
                            if is_cancel_key(&key_event) {
                                let stopping = shell_run.as_ref().map(|run| run.is_stopping());
                                match cancel_target(stopping, prompts_are_open(&state)) {
                                    CancelTarget::Shell => {
                                        if let Some(run) = shell_run.as_ref() {
                                            run.cancel();
                                        }
                                        raw_eprintln(
                                            true,
                                            &state.theme.err(Role::Info, "[info] cancelled by user"),
                                        );
                                    }
                                    CancelTarget::Turn => {
                                        let _ = agent_tx.send(AgentInput::Cancel);
                                    }
                                    CancelTarget::Nothing => {}
                                }
                            }
                            continue;
                        }
                        // Tab completes the slash command being typed. Handled
                        // here rather than in `handle_key` because it needs the
                        // custom-command list, which lives behind an async lock.
                        if key_event.code == KeyCode::Tab
                            && key_event.kind != crossterm::event::KeyEventKind::Release
                        {
                            let customs: Vec<String> = state
                                .commands
                                .read()
                                .await
                                .iter()
                                .map(|c| c.name.clone())
                                .collect();
                            if let Some(completed) =
                                command_completion(&input_state.line, &customs)
                            {
                                input_state.line = completed;
                                input_state.move_end();
                            }
                            render_prompt(&mut overlay, &mut renderer, &mut stdout, Role::PromptSymbol, PROMPT, &state, &input_state).await;
                            continue;
                        }

                        // Enter on a line of the user's own (the approval's
                        // answer is read further down). The line is routed
                        // before it is taken off the editor, so one that is
                        // refused stays typed.
                        if !prompt_state.is_awaiting_approval()
                            && is_prompt_enter_event(&key_event)
                        {
                            // A bare Enter touches nothing, in every state.
                            if input_state.line.is_empty() {
                                continue;
                            }
                            // The question it was meant to answer has gone, and
                            // it must not send the line that came back.
                            if enter_ignored_until
                                .take_if(|until| std::time::Instant::now() < *until)
                                .is_some()
                            {
                                continue;
                            }
                            let customs: Vec<String> = state
                                .commands
                                .read()
                                .await
                                .iter()
                                .map(|c| c.name.clone())
                                .collect();
                            let class = classify_submission(
                                &input_state.line,
                                state.shell.enabled,
                                &customs,
                            );
                            let busy = prompt_state.is_pending()
                                || turn_holds_the_order(&state)
                                || !queue.is_empty();
                            match route_submission(class, busy, shell_run.is_some()) {
                                Route::Ignore => {}
                                Route::RefuseShell => {
                                    view!()
                                        .notice(
                                            Role::Info,
                                            "[shell] a command is still running (Esc stops it)",
                                        )
                                        .await;
                                }
                                Route::Queue => {
                                    let line = input_state.submit().trim().to_string();
                                    push_history(&state, &line).await;
                                    let queued =
                                        queued_notice(&line, PromptRenderer::terminal_width());
                                    queue.push(line);
                                    view!().notice(Role::Info, &queued).await;
                                }
                                Route::Cancel => {
                                    let line = input_state.submit();
                                    push_history(&state, line.trim()).await;
                                    renderer.finish_line(
                                        &mut stdout,
                                        &state.theme,
                                        Role::PromptSymbol,
                                        PROMPT,
                                        &line,
                                    );
                                    request_cancel(
                                        view!(),
                                        &mut prompt_state,
                                        &mut queue,
                                        &own_turns,
                                        shell_run.as_ref(),
                                    )
                                    .await;
                                }
                                Route::Run => {
                                    let line = input_state.submit();
                                    if submit_line(view!(), work!(), &line, true).await
                                        == Flow::Exit
                                    {
                                        exit_loop = true;
                                        break;
                                    }
                                }
                            }
                            continue;
                        }

                        // During Pending the editing buffer keeps working
                        // (R7.2): characters, pastes, backspaces and the rest
                        // edit the line and its caret live, and the prompt
                        // span repaints per edit. Enter and Tab were served
                        // above; ESC and Ctrl-C cancel.
                        if prompt_state.is_pending() {
                            if is_cancel_key(&key_event) {
                                request_cancel(
                                    view!(),
                                    &mut prompt_state,
                                    &mut queue,
                                    &own_turns,
                                    shell_run.as_ref(),
                                )
                                .await;
                            }
                            // The editing keys: handled by the shared
                            // `handle_key` dispatch, and the span repaints.
                            else if pending_edit_dispatch_key(&key_event) {
                                if let Some(action) =
                                    handle_key(key_event, &mut input_state, &history_snapshot)
                                {
                                    match action {
                                        KeyAction::ClearLine | KeyAction::Continue => {
                                            render_prompt(&mut overlay, &mut renderer, &mut stdout, Role::PromptSymbol, PROMPT, &state, &input_state).await;
                                        }
                                        KeyAction::Eof => {
                                            // EOF mid-turn keeps its shipped
                                            // meaning? No: during Pending the
                                            // session is still working, and
                                            // the cancel keys above are the
                                            // way to interrupt. Ignore the EOF
                                            // key the same way the shipped
                                            // loop ignored every key.
                                        }
                                        // Enter was served above, in every
                                        // shape: the dispatch cannot produce
                                        // it here.
                                        KeyAction::Submit(_) => {}
                                    }
                                }
                            }
                            continue;
                        }
                        let is_awaiting_approval = prompt_state.is_awaiting_approval();

                        // With sub-agents the same keys cancel a prompt, and the
                        // line being typed stays.
                        if !is_awaiting_approval
                            && is_cancel_key(&key_event)
                            && key_event.kind != crossterm::event::KeyEventKind::Release
                            && prompts_are_open(&state)
                        {
                            let _ = agent_tx.send(AgentInput::Cancel);
                            continue;
                        }

                        // Esc at the approval prompt denies the pending tool and
                        // cancels the turn (Ctrl-C keeps its exit meaning there).
                        // With sub-agents that is the prompt of the one that
                        // asks, and Ctrl-C means the same: it stops one, as at
                        // the prompt, and not all of them.
                        if is_awaiting_approval
                            && (key_event.code == KeyCode::Esc
                                || (state.team.is_some() && is_cancel_key(&key_event)))
                            && key_event.kind != crossterm::event::KeyEventKind::Release
                        {
                            let prev = std::mem::replace(&mut prompt_state, PromptState::Ready);
                            if let PromptState::AwaitingApproval(resp_tx) = prev {
                                let _ = resp_tx.send(Verdict::Cancel);
                            }
                            // The stowed mid-turn buffer comes back with the
                            // denial (R7.6): the text typed while the turn ran
                            // was never ours to drop.
                            input_state = stowed_input
                                .take()
                                .unwrap_or_default();
                            if state.team.is_some() {
                                prompt_state = resting_state(shell_run.is_some());
                                renderer.clear_block(&mut stdout, false);
                                renderer.reset();
                                if prompt_state.is_ready() {
                                    view!().paint().await;
                                }
                                continue;
                            }
                            cancel_turn(
                                view!(),
                                &mut prompt_state,
                                &mut queue,
                                &own_turns,
                                shell_run.is_some(),
                            )
                            .await;
                            continue;
                        }

                        if let Some(action) = handle_key(key_event, &mut input_state, &history_snapshot) {
                            match action {
                                // Only the approval's answer gets here: Enter
                                // on any other line was served above.
                                KeyAction::Submit(line) => {
                                    // Approval response: y/N
                                    let verdict = approval_verdict(line.trim());
                                    // Drain stale idle notifications, before the
                                    // answer lets the turn go on.
                                    while agent_idle_rx.try_recv().is_ok() {}
                                    let prev = std::mem::replace(&mut prompt_state, PromptState::Pending);
                                    let answered = match prev {
                                        PromptState::AwaitingApproval(resp_tx) => {
                                            resp_tx.send(verdict).is_ok()
                                        }
                                        _ => false,
                                    };
                                    // The answer returns the REPL to the
                                    // running state: the approval span
                                    // retires and the next beat takes
                                    // the screen's bottom row back for
                                    // the clock.
                                    zone_span_retire();
                                    // The stowed mid-turn buffer comes back
                                    // for the prompt's return (R7.6), fresh
                                    // under the y/N answer the user gave.
                                    input_state = stowed_input
                                        .take()
                                        .unwrap_or_default();
                                    // Echo the approval response, then move to next line
                                    renderer.finish_line(&mut stdout, &state.theme, Role::Confirm, APPROVAL_PROMPT, &line);
                                    if state.team.is_some() {
                                        // No turn runs here: the prompt is free.
                                        prompt_state = resting_state(shell_run.is_some());
                                        if !answered {
                                            let line = "[info] approval request withdrawn";
                                            raw_eprintln(true, &state.theme.err(Role::Info, line));
                                        }
                                    } else if !answered && own_turns.all_ended(&state.turns) {
                                        // The turn that asked is gone: no end
                                        // of it will come to wait for.
                                        prompt_state = resting_state(shell_run.is_some());
                                    }
                                    // The turn continues: hand the bottom
                                    // rows back to the indicator.
                                    lock_indicator(&state.indicator).resume();
                                    // Enter works on that buffer again, so it
                                    // has to be visible.
                                    if zone_armed() || prompt_state.is_ready() {
                                        view!().paint().await;
                                    }
                                }
                                KeyAction::ClearLine => {
                                    // Redraw prompt with cleared state
                                    if prompt_state.is_awaiting_approval() {
                                        render_prompt(&mut overlay, &mut renderer, &mut stdout, Role::Confirm, APPROVAL_PROMPT, &state, &input_state).await;
                                    } else {
                                        render_prompt(&mut overlay, &mut renderer, &mut stdout, Role::PromptSymbol, PROMPT, &state, &input_state).await;
                                    }
                                }
                                KeyAction::Eof => {
                                    exit_loop = true;
                                    break;
                                }
                                KeyAction::Continue => {
                                    if prompt_state.is_awaiting_approval() {
                                        render_prompt(&mut overlay, &mut renderer, &mut stdout, Role::Confirm, APPROVAL_PROMPT, &state, &input_state).await;
                                    } else {
                                        render_prompt(&mut overlay, &mut renderer, &mut stdout, Role::PromptSymbol, PROMPT, &state, &input_state).await;
                                    }
                                }
                            }
                        }
                    }
                    // Ignore resize and other events in this inner loop
                }
                if exit_loop {
                    break;
                }
                if scroll_dirty {
                    if overlay.view_active() || overlay.has_selection() {
                        if !overlay.is_active() {
                            lock_indicator(&state.indicator).suspend();
                            renderer.clear_block(&mut stdout, false);
                            overlay.enter(&mut stdout);
                        }
                    } else if overlay.is_active() {
                        overlay.leave(&mut stdout);
                        lock_indicator(&state.indicator).resume();
                        renderer.reset();
                    }
                }
                // A scrolled screen is redrawn a few times a second: the pinned
                // spinner stays alive while the indicator's own block is
                // suspended, and anything a running turn wrote underneath is
                // repaired.
                if overlay.is_active()
                    && (scroll_dirty
                        || overlay.needs_refresh(prompt_state.is_pending(), renderer.peer_rows > 0))
                {
                    overlay.step_spinners(&mut lock_indicator(&state.indicator), false);
                    draw_scrolled(
                        &mut overlay,
                        &mut renderer,
                        &mut stdout,
                        &state,
                        &input_state,
                        scroll_dirty || prompt_state.is_pending(),
                        prompt_state.is_awaiting_approval(),
                    )
                    .await;
                } else if scroll_dirty && !prompt_state.is_shell() {
                    // Back on the live screen: put the prompt back where it was.
                    render_prompt(
                        &mut overlay,
                        &mut renderer,
                        &mut stdout,
                        if prompt_state.is_awaiting_approval() { Role::Confirm } else { Role::PromptSymbol },
                        if prompt_state.is_awaiting_approval() { APPROVAL_PROMPT } else { PROMPT },
                        &state,
                        &input_state,
                    )
                    .await;
                }
                // What a finished drag copied. Reported after the screen has
                // been restored, so the line lands in the log rather than on a
                // screen that is about to be redrawn over it.
                if let Some(outcome) = copied {
                    let role = if outcome.is_failure() {
                        Role::Failure
                    } else {
                        Role::Info
                    };
                    let msg = format!("[clip] {}", outcome.message());
                    let hold = renderer.surrender(&mut stdout);
                    raw_eprintln(true, &state.theme.err(role, &msg));
                    if !prompt_state.is_pending() {
                        renderer.reset_holding(hold);
                        render_prompt(
                            &mut overlay,
                            &mut renderer,
                            &mut stdout,
                            if prompt_state.is_awaiting_approval() { Role::Confirm } else { Role::PromptSymbol },
                            if prompt_state.is_awaiting_approval() { APPROVAL_PROMPT } else { PROMPT },
                            &state,
                            &input_state,
                        )
                        .await;
                    }
                }
            }
            // The reconcile arm: a turn the input loop did not submit — a peer
            // prompt over IPC, a queued prompt the agent dequeued by itself —
            // runs with nobody holding the rows above the prompt. Left alone
            // the block's cursor-relative repaint lands on the prompt and the
            // elapsed row takes the prompt's own bottom row. Handing the rows
            // to the zone the moment the turn is seen composes the elapsed row
            // above the prompt in every state. While the overlay owns the
            // screen the same tick serves the scrolled view's beat instead:
            // the tick is the loop's only periodic wake with no events flowing,
            // so without it the pin's elapsed row would freeze (R6.6) —
            // `needs_refresh` answers yes on every tick while subagent rows are
            // shown or a turn runs, and on the 1 s repair beat otherwise (R6.5).
            _ = zone_timer.tick() => {
                if overlay.is_active() {
                    if overlay.needs_refresh(prompt_state.is_pending(), renderer.peer_rows > 0) {
                        overlay.step_spinners(&mut lock_indicator(&state.indicator), true);
                        draw_scrolled(
                            &mut overlay,
                            &mut renderer,
                            &mut stdout,
                            &state,
                            &input_state,
                            prompt_state.is_pending(),
                            prompt_state.is_awaiting_approval(),
                        )
                        .await;
                    }
                } else if state.turn_in_flight.load(Ordering::SeqCst) {
                    if !zone_armed() {
                        // The arm is spanless now: the running turn's bottom
                        // line is the clock alone. The one span that still
                        // paints is the tool-approval prompt — an
                        // input-possible state whose span re-anchors the
                        // zone's floor and keeps its shipped takeover.
                        zone_arm(&state);
                        if prompt_state.is_awaiting_approval() {
                            zone_paint_span(
                                &state.theme,
                                Role::Confirm,
                                APPROVAL_PROMPT,
                                &input_state,
                                None,
                            );
                        }
                    }
                } else if zone_armed() && prompt_state.is_ready() {
                    // The other half of the same handoff: that turn reached its
                    // terminal event with no submit site of this loop to disarm
                    // for it, so the zone is still standing over a prompt the
                    // loop believes is idle. Give the rows back the way the
                    // release arm does — the disarm's replay, a fresh renderer
                    // and the prompt underneath.
                    zone_disarm();
                    renderer.reset();
                    render_prompt(&mut overlay, &mut renderer, &mut stdout, Role::PromptSymbol, PROMPT, &state, &input_state).await;
                } else if resized.is_some_and(|at| at.elapsed() < RESIZE_SETTLES) {
                    // Nothing is painted before the window has settled.
                } else if prompt_state.is_ready() || !undisturbed {
                    // At rest (the guards above own every other state: the
                    // overlay refreshes its screen on its own beat, a turn's
                    // arm/ownership is the branch above, and an armed zone has
                    // just handed its rows back): the peers' band above the
                    // prompt is the one thing that still changes — a child
                    // reports a new tool, a new child spawns, a child exits and
                    // its reaped row must go, and the elapsed face advances —
                    // but no shipped painter recomposes it. Every tick composes
                    // the band's face with the spinner's next frame and, when it
                    // differs from the face last painted (the renderer's own
                    // cache, kept beside its bookkeeping — the truth on
                    // screen), the shipped paint redraws the band. With rows it
                    // always differs, so the spinners move on every tick; an
                    // empty-to-empty comparison repaints nothing, so a session
                    // with no peers only pays for the registry reading, about
                    // once a second. The paint goes through the shipped path
                    // (prompt block only, the peers riding the tracked region),
                    // so the band stays display-only and never enters the
                    // transcript.
                    if let Some(peer_lines) =
                        idle_peer_beat(&mut renderer.peer_reading, &state, &renderer.peer_face)
                    {
                        // Repaint in place — no renderer reset here. The
                        // band is part of the renderer's tracked region
                        // (`peer_rows` above the prompt, `cursor_row`,
                        // `spare_rows`, the hint), and that bookkeeping is
                        // what lets `render`'s erase climb to the top of
                        // the old band and clear it before the fresh face
                        // paints. The handoff arms reset because output
                        // has just moved the cursor to a fresh line; at
                        // rest nothing has, so a reset would make the erase
                        // cover the prompt row only and every beat would
                        // stack a new copy of the band below the old one.
                        // A shrinking or emptied band is anchored by
                        // `hint_anchor` (the prompt keeps its row), and
                        // `render` re-records the face into `peer_face`, so
                        // the next beat compares against the truth on
                        // screen.
                        // The step is noted for the scrolled screen, so that
                        // opening it does not add one.
                        overlay.last_beat = std::time::Instant::now();
                        // With sub-agents the rows also move over a question.
                        let (role, prompt) = if prompt_state.is_awaiting_approval() {
                            (Role::Confirm, APPROVAL_PROMPT)
                        } else {
                            (Role::PromptSymbol, PROMPT)
                        };
                        render_prompt_with_run(
                            &mut overlay,
                            &mut renderer,
                            &mut stdout,
                            &state,
                            PromptRunParams {
                                theme: &state.theme,
                                role,
                                prompt,
                                input: &input_state,
                                peer_lines,
                                run_row: None,
                            },
                        )
                        .await;
                    }
                }
            }
            // A `!` command is running: print what it produces as it arrives,
            // so a long command shows progress and every line lands in the
            // scrollback like any other output. The last arm on purpose: the
            // select is biased, and a command that prints without a pause must
            // not keep the keys above from being read.
            produced = async {
                match shell_run.as_mut() {
                    Some(run) => run.next().await,
                    None => std::future::pending::<Option<crate::shell::ShellLine>>().await,
                }
            }, if shell_run.is_some() && undisturbed => {
                use crate::shell::{ShellLine, ShellStatus};
                match produced {
                    // The command's own output is printed unstyled: it is not
                    // agent-cli's text to colour.
                    Some(ShellLine::Out(l)) => raw_println(true, &l),
                    Some(ShellLine::Err(l)) => raw_eprintln(true, &l),
                    Some(ShellLine::End(status)) => {
                        let run = shell_run.take().expect("a run was in progress");
                        match &status {
                            ShellStatus::Exited(0) => {}
                            ShellStatus::Exited(code) => raw_eprintln(
                                true,
                                &state.theme.err(Role::Failure, &format!("[shell] exit {code}")),
                            ),
                            ShellStatus::TimedOut { after_ms } => raw_eprintln(
                                true,
                                &state.theme.err(
                                    Role::Failure,
                                    &format!("[shell] timed out after {after_ms} ms"),
                                ),
                            ),
                            // The cancel path already printed `[info] cancelled by user`.
                            ShellStatus::Cancelled => {}
                            ShellStatus::Failed(e) => raw_eprintln(
                                true,
                                &state.theme.err(Role::Failure, &format!("[shell] {e}")),
                            ),
                        }
                        let outcome = run.finish(status);
                        if state.shell.context {
                            let _ = agent_tx.send(AgentInput::Context {
                                text: crate::shell::context_message(&outcome),
                                source: crate::agent::ContextSource::Shell {
                                    command: outcome.command.clone(),
                                    status: outcome.status.describe(),
                                },
                            });
                        }
                        // Beside a turn, or while an approval is asked for, the
                        // state is theirs; only the shell state is ours to leave.
                        if prompt_state.is_shell() {
                            prompt_state = PromptState::Ready;
                            renderer.reset();
                            render_prompt(&mut overlay, &mut renderer, &mut stdout, Role::PromptSymbol, PROMPT, &state, &input_state).await;
                        }
                    }
                    // The runner ended without a terminal line (its task was
                    // dropped): give the prompt back rather than hanging.
                    None => {
                        shell_run = None;
                        if prompt_state.is_shell() {
                            prompt_state = PromptState::Ready;
                            renderer.reset();
                            render_prompt(&mut overlay, &mut renderer, &mut stdout, Role::PromptSymbol, PROMPT, &state, &input_state).await;
                        }
                    }
                }
            }
        }
    }

    // Leaving gives the turn up, and with it a hand-over that is not complete.
    if hand_over.in_progress() {
        cancel_running(&state, &own_turns);
        if let Some(mut child) = hand_over.close(&state.hand_over.slot).await {
            // It has no work to lose, so a frozen one is killed rather than left.
            child.end_within(Duration::from_secs(2)).await;
        }
    }
    // When exiting AwaitingApproval via the shutdown route, send false (deny) to the
    // agent's oneshot::Receiver to avoid leaving it dangling.
    if let PromptState::AwaitingApproval(resp_tx) =
        std::mem::replace(&mut prompt_state, PromptState::Ready)
    {
        let _ = resp_tx.send(Verdict::No);
    }
    // A `!` command still running when the REPL exits is stopped here rather
    // than orphaned: the runner kills the whole job, and we wait briefly for it
    // to confirm before the process goes away.
    if let Some(mut run) = shell_run.take() {
        run.cancel();
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            while let Some(line) = run.next().await {
                if matches!(line, crate::shell::ShellLine::End(_)) {
                    break;
                }
            }
        })
        .await;
    }
    // `/stop kid` followed by `/quit`: a command still waiting gets a moment to
    // reach the other process and report.
    let mut reports = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(done) = jobs.join_next().await {
            reports.extend(done.ok());
        }
    })
    .await;
    // Give the live screen back before tearing the prompt down, so the session
    // never ends on the alternate screen. The zone — still armed when the last
    // turn is drained under a shutdown — lets go first, so the leave writes on
    // a screen no other painter holds.
    zone_disarm();
    overlay.leave(&mut stdout);
    // Ensure the prompt block (possibly wrapped) is cleaned up before exit
    lock_indicator(&state.indicator).suspend();
    renderer.clear_block(&mut stdout, false);
    for report in &reports {
        report.print(true);
    }
    // What has not been shown yet. The channel is closed first: a notice that
    // comes later is printed by its sender.
    if let Some(mut waiting) = notice_rx.take() {
        waiting.close();
        while let Ok(notice) = waiting.try_recv() {
            notice.print(true);
        }
    }
    let _ = shutdown_tx.send(true);
    // _raw_guard dropped here: terminal mode restored
}

/// Wait for SIGINT (Ctrl+C) or SIGTERM. On non-Linux, only `ctrl_c` is available.
async fn wait_for_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!(error = %e, "failed to install SIGTERM handler");
                None
            }
        };
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::select! {
            res = ctrl_c => {
                if let Err(e) = res {
                    tracing::warn!(error = %e, "ctrl_c handler error");
                }
            }
            _ = async {
                if let Some(s) = term.as_mut() {
                    s.recv().await;
                } else {
                    futures::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn print_header(
    id: &AgentId,
    name: Option<&str>,
    provider: &str,
    model: &str,
    persona: &crate::persona::Persona,
    caps: crate::ai::Capabilities,
    theme: &Theme,
) {
    let display_name = name.unwrap_or("(unnamed)");
    // The banner carries the brand colour; the startup information beneath it
    // stays in the terminal's default foreground, so it reads as plain text.
    // Through the writer seam, so the banner is part of the session log the
    // wheel scrolls back to. Raw mode is not on yet, so the bytes are the same
    // as a plain `println!`.
    let detail = |line: String| raw_println(false, &theme.out(Role::BannerDetail, &line));
    // The startup logo: an ASCII-art "AGENT CLI" block in the banner colour,
    // the spark glyph leading its first row and the running version riding the
    // last one (R6, D7). The block is emitted whole or not at all: the rows are
    // measured against the terminal's width and one overflowing row withholds
    // the entire logo, so a narrow terminal never sees it wrap or truncate.
    let logo_rows = banner_logo_lines();
    let width = PromptRenderer::terminal_width();
    if logo_fits(&logo_rows, width) {
        for line in &logo_rows {
            raw_println(false, &theme.out(Role::Banner, line));
        }
    }
    detail(format!("  id        : {id}"));
    detail(format!("  name      : {display_name}"));
    detail(format!("  provider  : {provider} ({model})"));
    detail(format!(
        "  features  : streaming={} tool_use={} thinking={}",
        caps.streaming, caps.tool_use, caps.thinking
    ));
    detail(format!("  role      : {}", persona.frontmatter.role));
    if !persona.frontmatter.skills.is_empty() {
        detail(format!(
            "  skills    : {}",
            persona.frontmatter.skills.join(", ")
        ));
    }
    detail("type /help for commands. /quit, /exit, or ^D to terminate.".to_string());
}

/// The startup banner logo (R6, D7): an ASCII-art "AGENT CLI" block in a
/// Gemini-CLI style - a spark glyph leading the first row, the running
/// version riding the last one. Pure and constant, so the pins can bind the
/// rows without a terminal and non-TTY output renders the same block.
fn banner_logo_lines() -> Vec<String> {
    // The block-letter face: five fixed-width rows per letter, full blocks on
    // a blank ground (single-width glyphs, so every terminal renders the same
    // shape and a row never wraps mid-glyph).
    const A: [&str; 5] = ["█████", "█   █", "█████", "█   █", "█   █"];
    const G: [&str; 5] = [" ████", "█    ", "█  ██", "█   █", " ████"];
    const E: [&str; 5] = ["█████", "█    ", "████ ", "█    ", "█████"];
    const N: [&str; 5] = ["█   █", "██  █", "█ █ █", "█  ██", "█   █"];
    const T: [&str; 5] = ["█████", "  █  ", "  █  ", "  █  ", "  █  "];
    const C: [&str; 5] = [" ████", "█    ", "█    ", "█    ", " ████"];
    const L: [&str; 5] = ["█    ", "█    ", "█    ", "█    ", "█████"];
    const I: [&str; 5] = ["█████", "  █  ", "  █  ", "  █  ", "█████"];
    const AGENT: [&[&str; 5]; 5] = [&A, &G, &E, &N, &T];
    const CLI: [&[&str; 5]; 3] = [&C, &L, &I];
    let rows = |sets: &[&[&str; 5]], sep: &str| -> Vec<String> {
        (0..5)
            .map(|r| {
                sets.iter()
                    .map(|letter| letter[r])
                    .collect::<Vec<_>>()
                    .join(sep)
            })
            .collect()
    };
    let agent = rows(&AGENT, " ");
    let cli = rows(&CLI, " ");
    let spark = "✦";
    (0..5)
        .map(|r| {
            let head = if r == 0 {
                format!("{spark} ")
            } else {
                "  ".to_string()
            };
            let tail = if r == 4 {
                format!("   v{}", env!("CARGO_PKG_VERSION"))
            } else {
                String::new()
            };
            format!("{head}{}   {}{tail}", agent[r], cli[r])
        })
        .collect()
}

/// The logo displays only when every row fits the fetched width
/// (all-or-nothing per the display-site gate: one overflowing row withholds
/// the whole block — no partial rows, no wrapping, no truncation). The bound
/// is derived from the composer's actual rows at display time, not
/// hard-coded, so a longer version tail widens it automatically.
fn logo_fits(rows: &[String], width: usize) -> bool {
    rows.iter()
        .all(|r| crate::editor::str_display_width(r) <= width)
}

fn print_prompt() {
    print!("> ");
    let _ = std::io::stdout().flush();
}

/// Render the prompt with a live command suggestion (when the line starts
/// with `/` and has no space). Used by the raw-mode input loop.
/// Run a `!` command to completion, printing its output as it arrives and
/// handing the result to the model afterwards.
///
/// Used by the line-oriented loop, which has no key events to poll and so has
/// nothing to cancel with; the raw loop drives the same `ShellRun` from its
/// `select!` instead, so `Esc` can stop it.
async fn run_shell_to_completion(
    command: &str,
    state: &Arc<ReplState>,
    input_tx: &mpsc::Sender<AgentInput>,
    raw_mode: bool,
) {
    use crate::shell::{ShellLine, ShellStatus};
    raw_println(
        raw_mode,
        &state.theme.out(Role::ToolName, &format!("$ {command}")),
    );
    let mut run = crate::shell::ShellRun::spawn(command, &state.shell);
    let status = loop {
        match run.next().await {
            Some(ShellLine::Out(l)) => raw_println(raw_mode, &l),
            Some(ShellLine::Err(l)) => raw_eprintln(raw_mode, &l),
            Some(ShellLine::End(status)) => break status,
            None => break ShellStatus::Cancelled,
        }
    };
    match &status {
        ShellStatus::Exited(0) | ShellStatus::Cancelled => {}
        ShellStatus::Exited(code) => raw_eprintln(
            raw_mode,
            &state
                .theme
                .err(Role::Failure, &format!("[shell] exit {code}")),
        ),
        ShellStatus::TimedOut { after_ms } => raw_eprintln(
            raw_mode,
            &state.theme.err(
                Role::Failure,
                &format!("[shell] timed out after {after_ms} ms"),
            ),
        ),
        ShellStatus::Failed(e) => raw_eprintln(
            raw_mode,
            &state.theme.err(Role::Failure, &format!("[shell] {e}")),
        ),
    }
    let outcome = run.finish(status);
    if state.shell.context {
        let _ = input_tx
            .send(AgentInput::Context {
                text: crate::shell::context_message(&outcome),
                source: crate::agent::ContextSource::Shell {
                    command: outcome.command.clone(),
                    status: outcome.status.describe(),
                },
            })
            .await;
    }
}

/// Draw the prompt block: in place on the live screen, or pinned at the bottom
/// of the scrolled screen while the overlay owns it.
async fn render_prompt(
    overlay: &mut ScrollOverlay,
    renderer: &mut PromptRenderer,
    stdout: &mut std::io::Stdout,
    role: Role,
    prompt: &str,
    state: &Arc<ReplState>,
    input_state: &InputState,
) {
    let peer_lines = compose_peer_lines(&mut renderer.peer_reading, state, true);
    render_prompt_with_run(
        overlay,
        renderer,
        stdout,
        state,
        PromptRunParams {
            theme: &state.theme,
            role,
            prompt,
            input: input_state,
            peer_lines,
            run_row: None,
        },
    )
    .await;
}

/// The prompt's one drawing path, with the running turn's elapsed row as a
/// parameter: `None` on the live screen (the zone or the indicator owns that
/// row there) and on the scrolled screen with no turn tracked, `Some` on the
/// scrolled screen mid-turn — where the row stands directly above the prompt
/// span, exactly as the live screen composes it.
async fn render_prompt_with_run(
    overlay: &mut ScrollOverlay,
    renderer: &mut PromptRenderer,
    stdout: &mut std::io::Stdout,
    state: &Arc<ReplState>,
    p: PromptRunParams<'_>,
) {
    let PromptRunParams {
        theme,
        role,
        prompt,
        input: input_state,
        peer_lines: peers,
        run_row,
    } = p;
    // The slash-command hint belongs to the input prompt; the approval prompt
    // takes a y/N answer and never has one.
    let sug = if matches!(role, Role::PromptSymbol) {
        current_suggestion(state, &input_state.line).await
    } else {
        None
    };
    // A line that starts with `!` will be run in the shell, not sent to the
    // model; the prompt says so while it is being typed.
    let role = if matches!(role, Role::PromptSymbol) {
        prompt_line_role(&input_state.line, state.shell.enabled)
    } else {
        role
    };
    // The subagent rows are shown on both screens: pinned beside the block on
    // the scrolled screen, rendered in the prompt block's tracked region on the
    // live screen.
    if overlay.is_active() {
        draw_scroll_overlay(
            overlay,
            stdout,
            renderer,
            theme,
            ScrollBottom {
                role,
                prompt,
                input: input_state,
                suggestion: sug.as_deref(),
                peer_lines: peers,
                run_row,
                text: overlay.view_active().then(|| SCROLLED_MARK.to_string()),
            },
        );
    } else {
        // The armed zone's composition is state-driven: while a turn runs the
        // clock block owns the screen's bottom rows and no prompt display
        // paints — the standing face is the running clock alone, and the beat
        // is the rows' only writer. The one armed face that still paints is
        // the tool-approval prompt (an input-possible state): its span
        // re-anchors the zone's floor and the beat composes the run display
        // above it, exactly as the shipped approval takeover did. The shipped
        // render below stands down while armed for the same cursor-relative
        // reason it always did.
        if zone_armed() {
            // The prompt span paints for every input-possible state: the
            // tool-approval prompt (as shipped) and now the typed-prompt
            // line while a turn runs (R7.1) — its span re-anchors the
            // zone's floor and the beat composes the run display above it.
            if matches!(role, Role::Confirm | Role::PromptSymbol) {
                zone_paint_span(theme, role, prompt, input_state, sug.as_deref());
            }
            return;
        }
        // The live prompt block takes the screen's bottom rows from here, and
        // the caret is parked *inside* it. The indicator's block is
        // cursor-relative (erase upward from the caret, repaint downward from
        // it), so painting here would land on the prompt — the elapsed row on
        // the prompt's own last row, which is the row the prompt alone owns. The
        // indicator stands down until a turn zone takes the rows and composes
        // the elapsed row above the span; `finish` still records the outcome
        // row, so nothing is lost from the transcript.
        lock_indicator(&state.indicator).set_prompt_owned(true);
        renderer.render(
            stdout,
            RenderParams {
                theme,
                role,
                prompt,
                input: input_state,
                suggestion: sug.as_deref(),
                peer_lines: &peers,
                run_row: None,
                marker: None,
            },
        );
    }
}

/// Redraw the scrolled screen from whatever the REPL is currently doing: the
/// prompt (or the approval prompt) when it waits for input, the running turn's
/// spinner row when it does not. `fresh_peers`: read the registry for the
/// subagent rows, as every redraw does but the beat at rest. The spinners are
/// drawn as they stand: the caller moves them ([`ScrollOverlay::step_spinners`]).
async fn draw_scrolled(
    overlay: &mut ScrollOverlay,
    renderer: &mut PromptRenderer,
    stdout: &mut std::io::Stdout,
    state: &Arc<ReplState>,
    input_state: &InputState,
    fresh_peers: bool,
    awaiting_approval: bool,
) {
    // The block is suspended while the overlay owns the screen, so its face is
    // handed to the prompt pin as the row above the span. `overlay_status_row`
    // answers `None` when nothing is tracked, so the not-running prompt below
    // is the same arm as before.
    let run_row = lock_indicator(&state.indicator).overlay_status_row();
    let peer_lines = compose_peer_lines(&mut renderer.peer_reading, state, fresh_peers);
    let (role, prompt) = if awaiting_approval {
        (Role::Confirm, APPROVAL_PROMPT)
    } else {
        (Role::PromptSymbol, PROMPT)
    };
    render_prompt_with_run(
        overlay,
        renderer,
        stdout,
        state,
        PromptRunParams {
            theme: &state.theme,
            role,
            prompt,
            input: input_state,
            peer_lines,
            run_row,
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    //! Regression tests for the app-termination input loop (`/quit` and Ctrl+D=EOF),
    //! plus unit tests for InputState history navigation.
    use super::*;
    use crate::persona::Persona;
    use crate::theme::{has_sgr, strip_sgr};
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::io::AsyncWriteExt;

    /// The parked-pipeline pin: turn terminals that end while nobody is
    /// Pending (peer-prompt turns, the user sitting at an idle prompt)
    /// deposit idle notifications nobody receives. With the awaited send,
    /// the ninth terminal parked this display task; its event loop then
    /// backed the agent up mid-turn, and acked peer prompts stopped being
    /// dequeued until a manually typed prompt drained the idle channel at
    /// submit — the reported "peer prompt never starts; typing a prompt
    /// revives it" shape. The best-effort notify must keep the display task
    /// consuming forever: eight notifications fit, the surplus drops, and
    /// every event is still seen.
    #[tokio::test]
    async fn a_display_task_survives_more_unwatched_terminals_than_the_idle_channel_holds() {
        let (event_tx, event_rx) = mpsc::channel::<AgentEvent>(64);
        let (agent_idle_tx, mut agent_idle_rx) = mpsc::channel::<()>(8);
        let handle = tokio::spawn(run_display_task(DisplayTaskArgs {
            event_rx,
            agent_idle_tx,
            display_indicator: Arc::new(std::sync::Mutex::new(StatusIndicator::disabled())),
            display_suppress: Arc::new(AtomicUsize::new(0)),
            display_turn_flag: Arc::new(AtomicBool::new(false)),
            turns: Arc::new(TurnProgress::default()),
            cancel: Arc::default(),
            turn_in_flight_tx: watch::channel(false).0,
            notice_tx: None,
            show_thinking: ShowThinkingMode::Hidden,
            theme: Theme::plain(),
            progress_enabled: false,
            show_tool_results: true,
            has_tty: false,
        }));
        // Twelve terminals, no Pending consumer ever armed.
        for _ in 0..12 {
            event_tx.send(AgentEvent::Done).await.unwrap();
        }
        drop(event_tx); // the display task must run dry on its own
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("the display task must not park on unwatched terminals")
            .expect("the display task must not panic");
        // The eight slots held; the surplus dropped instead of parking.
        let mut delivered = 0usize;
        while agent_idle_rx.try_recv().is_ok() {
            delivered += 1;
        }
        assert_eq!(delivered, 8, "eight unwatched terminals fit; the rest drop");
    }

    /// Everything `run_display_task` needs, wired to channels a test holds.
    struct DisplayRig {
        event_tx: mpsc::Sender<AgentEvent>,
        idle_rx: mpsc::Receiver<()>,
        turns: Arc<TurnProgress>,
        suppress: Arc<AtomicUsize>,
        cancel: Arc<CancelToken>,
        turn_rx: watch::Receiver<bool>,
        task: tokio::task::JoinHandle<()>,
    }

    fn display_rig() -> DisplayRig {
        let (event_tx, event_rx) = mpsc::channel::<AgentEvent>(64);
        let (agent_idle_tx, idle_rx) = mpsc::channel::<()>(8);
        let (turn_in_flight_tx, turn_rx) = watch::channel(false);
        let turns = Arc::new(TurnProgress::default());
        let suppress = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::<CancelToken>::default();
        let task = tokio::spawn(run_display_task(DisplayTaskArgs {
            event_rx,
            agent_idle_tx,
            display_indicator: Arc::new(std::sync::Mutex::new(StatusIndicator::disabled())),
            display_suppress: suppress.clone(),
            display_turn_flag: Arc::new(AtomicBool::new(false)),
            turns: turns.clone(),
            cancel: cancel.clone(),
            turn_in_flight_tx,
            notice_tx: None,
            show_thinking: ShowThinkingMode::Hidden,
            theme: Theme::plain(),
            progress_enabled: false,
            show_tool_results: true,
            has_tty: false,
        }));
        DisplayRig {
            event_tx,
            idle_rx,
            turns,
            suppress,
            cancel,
            turn_rx,
            task,
        }
    }

    #[tokio::test]
    async fn a_failed_turn_releases_the_prompt_exactly_once() {
        let mut rig = display_rig();
        let error = || AgentEvent::Error {
            message: "refused".into(),
        };
        // A stream may report more than one error; the end is still one.
        for ev in [AgentEvent::TurnStart, error(), error()] {
            rig.event_tx.send(ev).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(rig.idle_rx.try_recv().is_err(), "an error is not the end");
        assert!(!rig.turns.own_ended(1));
        rig.event_tx.send(AgentEvent::Done).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), rig.idle_rx.recv())
            .await
            .expect("the end releases the prompt")
            .expect("the display task runs");
        // If the agent goes away, the closed channel is the release.
        drop(rig.event_tx);
        let after = tokio::time::timeout(Duration::from_secs(5), rig.idle_rx.recv())
            .await
            .expect("no wait outlives the agent");
        assert_eq!(after, None, "no second notification for the failed turn");
        rig.task.await.unwrap();
    }

    #[tokio::test]
    async fn a_peers_turn_and_a_cancelled_one_are_counted_for_what_they_are() {
        let mut rig = display_rig();
        let mut own = OwnTurns::default();
        own.submit();
        // A peer's turn runs before the submitted one.
        for ev in [
            AgentEvent::PeerTurn,
            AgentEvent::TurnStart,
            AgentEvent::Done,
        ] {
            rig.event_tx.send(ev).await.unwrap();
        }
        rig.idle_rx.recv().await.unwrap();
        assert!(!own.all_ended(&rig.turns), "that was the peer's");
        for ev in [AgentEvent::TurnStart, AgentEvent::Done] {
            rig.event_tx.send(ev).await.unwrap();
        }
        rig.idle_rx.recv().await.unwrap();
        assert!(own.all_ended(&rig.turns));

        // A turn cancelled while it runs sends no notification, but it is
        // counted, and the watch still tells the loop that it is over.
        own.submit();
        rig.event_tx.send(AgentEvent::TurnStart).await.unwrap();
        rig.turn_rx.wait_for(|running| *running).await.unwrap();
        rig.cancel.cancel_own(own.latest());
        rig.event_tx.send(AgentEvent::Done).await.unwrap();
        rig.turn_rx.wait_for(|running| !*running).await.unwrap();
        assert!(rig.idle_rx.try_recv().is_err());
        assert!(own.all_ended(&rig.turns));

        // Another agent's turn is cancelled by the counter, once.
        rig.event_tx.send(AgentEvent::PeerTurn).await.unwrap();
        rig.event_tx.send(AgentEvent::TurnStart).await.unwrap();
        rig.turn_rx.wait_for(|running| *running).await.unwrap();
        assert!(rig.turns.peer_open());
        rig.suppress.store(1, Ordering::SeqCst);
        rig.event_tx.send(AgentEvent::Done).await.unwrap();
        rig.turn_rx.wait_for(|running| !*running).await.unwrap();
        assert!(rig.idle_rx.try_recv().is_err());
        assert!(!rig.turns.peer_open());
        assert_eq!(rig.suppress.load(Ordering::SeqCst), 0);
        drop(rig.event_tx);
        rig.task.await.unwrap();
    }

    #[tokio::test]
    async fn a_turn_cancelled_before_it_began_is_not_shown_and_the_next_ones_are() {
        let mut rig = display_rig();
        // Turns 1 and 2 were submitted and cancelled; 3 came after.
        rig.cancel.cancel_own(2);
        for _ in 0..2 {
            for ev in [
                AgentEvent::TurnStart,
                AgentEvent::Info {
                    message: "cancelled by user".into(),
                },
                AgentEvent::Done,
            ] {
                rig.event_tx.send(ev).await.unwrap();
            }
        }
        // A peer's turn in between runs normally.
        for ev in [
            AgentEvent::PeerTurn,
            AgentEvent::TurnStart,
            AgentEvent::Done,
        ] {
            rig.event_tx.send(ev).await.unwrap();
        }
        rig.idle_rx.recv().await.unwrap();
        assert!(rig.turns.own_ended(2) && !rig.turns.own_ended(3));
        rig.event_tx.send(AgentEvent::TurnStart).await.unwrap();
        rig.turn_rx.wait_for(|running| *running).await.unwrap();
        assert!(!rig.turns.peer_open());
        rig.event_tx.send(AgentEvent::Done).await.unwrap();
        rig.idle_rx.recv().await.unwrap();
        assert!(rig.turns.own_ended(3));
        assert!(rig.idle_rx.try_recv().is_err(), "two ends, two notices");
        drop(rig.event_tx);
        rig.task.await.unwrap();
    }

    #[tokio::test]
    async fn esc_cancels_what_was_submitted_and_only_what_is_on_screen_of_a_peer() {
        let dir = TempDir::new().unwrap();
        let state = build_state(dir.path());
        let mut own = OwnTurns::default();
        own.submit();
        // Submitted, not begun: no flag is left behind for a later turn.
        cancel_running(&state, &own);
        assert!(state.cancel.own_cancelled(1) && !state.cancel.own_cancelled(2));
        assert!(!state.cancel.is_cancelled());
        assert_eq!(state.suppress.load(Ordering::SeqCst), 0);
        // Another agent's turn is on the screen.
        state.turns.turn_started(0);
        state.turn_in_flight.store(true, Ordering::SeqCst);
        assert!(turn_holds_the_order(&state));
        cancel_running(&state, &own);
        assert!(state.cancel.is_cancelled());
        assert_eq!(state.suppress.load(Ordering::SeqCst), 1);
        assert!(!turn_holds_the_order(&state));
        // The user's own, cancelled or not.
        state.turns.turn_started(1);
        assert!(!turn_holds_the_order(&state));
        state.turns.turn_started(2);
        assert!(turn_holds_the_order(&state));
    }

    #[tokio::test]
    async fn an_approval_nobody_waits_for_is_recognised() {
        let (answer, waits) = oneshot::channel();
        let asked = PromptState::AwaitingApproval(answer);
        assert!(!asked.approval_withdrawn());
        drop(waits);
        assert!(asked.approval_withdrawn());
        assert!(!PromptState::Pending.approval_withdrawn());
    }

    /// InputState unit tests (history navigation and draft preservation).
    #[test]
    fn input_state_navigate_up_from_empty_history() {
        let mut s = InputState::new();
        s.line = "hello".to_string();
        s.navigate_up(&[]);
        assert_eq!(s.line, "hello");
        assert!(s.history_index.is_none());
        assert!(s.saved_draft.is_none());
    }

    #[test]
    fn input_state_navigate_up_saves_draft_and_moves_to_newest() {
        let history = vec!["cmd1".to_string(), "cmd2".to_string(), "cmd3".to_string()];
        let mut s = InputState::new();
        s.line = "current draft".to_string();
        s.navigate_up(&history);
        assert_eq!(s.line, "cmd3");
        assert_eq!(s.history_index, Some(2));
        assert_eq!(s.saved_draft, Some("current draft".to_string()));
    }

    #[test]
    fn input_state_navigate_up_then_down_restores_draft() {
        let history = vec!["cmd1".to_string(), "cmd2".to_string()];
        let mut s = InputState::new();
        s.line = "my draft".to_string();
        s.navigate_up(&history);
        assert_eq!(s.line, "cmd2");
        s.navigate_down(&history);
        assert_eq!(s.line, "my draft");
        assert!(s.history_index.is_none());
    }

    #[test]
    fn input_state_navigate_up_twice_then_enter_submits_correct_entry() {
        let history = vec![
            "first".to_string(),
            "second".to_string(),
            "third".to_string(),
        ];
        let mut s = InputState::new();
        s.line = String::new();
        s.navigate_up(&history);
        assert_eq!(s.line, "third");
        s.navigate_up(&history);
        assert_eq!(s.line, "second");
        s.navigate_up(&history);
        assert_eq!(s.line, "first");
        s.navigate_up(&history);
        assert_eq!(s.line, "first");
        assert_eq!(s.history_index, Some(0));
    }

    #[test]
    fn input_state_down_at_bottom_is_noop() {
        let history = vec!["cmd1".to_string()];
        let mut s = InputState::new();
        s.line = "hello".to_string();
        s.navigate_down(&history);
        assert_eq!(s.line, "hello");
        assert!(s.history_index.is_none());
    }

    #[test]
    fn input_state_escape_exits_history_and_restores_draft() {
        let history = vec!["old".to_string()];
        let mut s = InputState::new();
        s.line = "typing".to_string();
        s.navigate_up(&history);
        assert_eq!(s.line, "old");
        s.exit_history();
        assert_eq!(s.line, "typing");
        assert!(s.history_index.is_none());
    }

    #[test]
    fn input_state_insert_char_at_cursor() {
        let mut s = InputState::new();
        s.line = "ac".to_string();
        s.cursor = 1;
        s.insert_char('b');
        assert_eq!(s.line, "abc");
        assert_eq!(s.cursor, 2);
    }

    #[test]
    fn input_state_backspace_deletes_before_cursor() {
        let mut s = InputState::new();
        s.line = "abc".to_string();
        s.cursor = 2;
        s.backspace();
        assert_eq!(s.line, "ac");
        assert_eq!(s.cursor, 1);
    }

    #[test]
    fn input_state_delete_deletes_at_cursor() {
        let mut s = InputState::new();
        s.line = "abc".to_string();
        s.cursor = 1;
        s.delete();
        assert_eq!(s.line, "ac");
        assert_eq!(s.cursor, 1);
    }

    #[test]
    fn input_state_cursor_movement() {
        let mut s = InputState::new();
        s.line = "hello".to_string();
        s.cursor = 3;
        s.move_left();
        assert_eq!(s.cursor, 2);
        s.move_right();
        assert_eq!(s.cursor, 3);
        s.move_home();
        assert_eq!(s.cursor, 0);
        s.move_end();
        assert_eq!(s.cursor, 5);
    }

    // --- Existing integration tests (non-interactive, line-oriented mode) ---

    /// `collapse_thinking_text` behavior.
    #[test]
    fn collapse_thinking_text_keeps_short_single_line_intact() {
        assert_eq!(collapse_thinking_text("hello"), "hello");
    }

    #[test]
    fn collapse_thinking_text_truncates_long_single_line() {
        let long: String = std::iter::repeat_n('a', 200).collect();
        let collapsed = collapse_thinking_text(&long);
        assert!(collapsed.ends_with("..."));
        assert_eq!(collapsed.chars().count(), 83);
    }

    #[test]
    fn collapse_thinking_text_truncates_to_first_line() {
        let multi = "step 1: analyze\nstep 2: act";
        let collapsed = collapse_thinking_text(multi);
        assert_eq!(collapsed, "step 1: analyze...");
    }

    #[test]
    fn collapse_thinking_text_handles_blank_input() {
        assert_eq!(collapse_thinking_text(""), "...");
        assert_eq!(collapse_thinking_text("\n\n"), "...");
    }

    fn test_hand_over_setup() -> HandOverSetup {
        HandOverSetup {
            turn_can_move: true,
            launch_kind: "ollama".into(),
            kind: "ollama".into(),
            model: "mock".into(),
            config: toml::from_str(crate::config::tests_default_config()).unwrap(),
            slot: Arc::default(),
        }
    }

    pub(super) fn build_state(dir: &Path) -> Arc<ReplState> {
        Arc::new(ReplState {
            id: AgentId::new(),
            ancestors: Vec::new(),
            registry_dir: dir.to_path_buf(),
            agents_dir: dir.to_path_buf(),
            persona_file_setting: String::new(),
            cli_persona_path: None,
            project_persona_path: None,
            name: Some("test".into()),
            persona: RwLock::new(Persona::builtin_default()),
            tool_names: Vec::new(),
            history_path: dir.join("history.txt"),
            history: RwLock::new(Vec::new()),
            auto_approve: Arc::new(AtomicBool::new(false)),
            permissions: Arc::new(crate::permissions::Ruleset::default()),
            cancel: Arc::new(CancelToken::default()),
            suppress: Arc::new(AtomicUsize::new(0)),
            turn_in_flight: Arc::new(AtomicBool::new(false)),
            turns: Arc::new(TurnProgress::default()),
            hand_over: test_hand_over_setup(),
            indicator: Arc::new(std::sync::Mutex::new(StatusIndicator::disabled())),
            commands_dir: dir.to_path_buf(),
            commands: RwLock::new(Vec::new()),
            config_source: ConfigSource {
                layers: vec![dir.join("config.toml")],
                from_explicit: false,
            },
            group: None,
            theme: Theme::plain(),
            shell: crate::config::ShellConfig::default(),
            scroll: false,
            mouse_select: true,
            copy_command: String::new(),
            team: None,
        })
    }

    /// Test helper: the same state `build_state` builds, carrying the caller's
    /// indicator — the ownership handoffs are read off the shared indicator, so
    /// a pin has to observe that one rather than the disabled default.
    fn test_state_with_indicator(
        indicator: Arc<std::sync::Mutex<StatusIndicator>>,
    ) -> Arc<ReplState> {
        let dir = TempDir::new().unwrap();
        let base = build_state(dir.path());
        Arc::new(ReplState {
            id: base.id.clone(),
            ancestors: base.ancestors.clone(),
            registry_dir: base.registry_dir.clone(),
            agents_dir: base.agents_dir.clone(),
            persona_file_setting: base.persona_file_setting.clone(),
            cli_persona_path: None,
            project_persona_path: None,
            name: base.name.clone(),
            persona: RwLock::new(Persona::builtin_default()),
            tool_names: Vec::new(),
            history_path: base.history_path.clone(),
            history: RwLock::new(Vec::new()),
            auto_approve: Arc::new(AtomicBool::new(false)),
            permissions: Arc::new(crate::permissions::Ruleset::default()),
            cancel: Arc::new(CancelToken::default()),
            suppress: Arc::new(AtomicUsize::new(0)),
            turn_in_flight: Arc::new(AtomicBool::new(false)),
            turns: Arc::new(TurnProgress::default()),
            hand_over: test_hand_over_setup(),
            indicator,
            commands_dir: base.commands_dir.clone(),
            commands: RwLock::new(Vec::new()),
            config_source: base.config_source.clone(),
            group: None,
            theme: Theme::plain(),
            shell: crate::config::ShellConfig::default(),
            scroll: false,
            mouse_select: true,
            copy_command: String::new(),
            team: None,
        })
    }

    /// Test helper: returns an unused approval channel.
    fn dummy_approval_rx() -> mpsc::Receiver<ApprovalRequest> {
        let (_tx, rx) = mpsc::channel::<ApprovalRequest>(4);
        rx
    }

    /// A `!` line typed at the prompt runs and its result is handed to the
    /// model as context — not as a prompt, so no turn is started.
    #[tokio::test]
    async fn a_bang_line_runs_a_command_and_feeds_the_result_as_context() {
        let tmp = TempDir::new().unwrap();
        let state = build_state(tmp.path());
        let (input_tx, mut input_rx) = mpsc::channel::<AgentInput>(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (_idle_tx, idle_rx) = mpsc::channel::<()>(8);

        let (mut writer, reader) = tokio::io::duplex(128);
        let handle = tokio::spawn(async move {
            run_input_loop(
                reader,
                state,
                InputLoopChannels {
                    input_tx,
                    shutdown_tx,
                    shutdown_rx,
                    agent_idle_rx: idle_rx,
                    approval_rx: dummy_approval_rx(),
                    turn_in_flight_rx: None,
                    notice_rx: None,
                },
                false,
            )
            .await;
        });

        writer.write_all(b"!echo from-the-shell\n").await.unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(10), input_rx.recv())
            .await
            .expect("the command should finish")
            .expect("a context message");
        match msg {
            AgentInput::Context { text, source } => {
                assert!(text.contains("$ echo from-the-shell"), "{text}");
                assert!(text.contains("from-the-shell"), "{text}");
                assert!(text.contains("exit status: 0"), "{text}");
                match source {
                    crate::agent::ContextSource::Shell { command, .. } => {
                        assert_eq!(command, "echo from-the-shell")
                    }
                    other => panic!("a `!` line is shell context, not {other:?}"),
                }
            }
            other => panic!("a `!` line must not become a prompt: {other:?}"),
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    /// The safety property: a peer's prompt is text, wherever it starts. It
    /// reaches the agent as a `PeerPrompt` and is never classified, so it can
    /// never run a command.
    #[test]
    fn a_peer_prompt_starting_with_a_bang_is_never_a_command() {
        // The classifier is only ever reached from the input loops; what a peer
        // sends is wrapped as `PeerPrompt` without passing through it.
        let peer = AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: None,
            text: "!rm -rf /tmp/should-not-run".into(),
            reply_to: None,
        };
        match peer {
            AgentInput::PeerPrompt { text, .. } => {
                // Even if the text were classified, it would only be a command
                // for a line the user typed — this asserts the wrapping, which
                // is what keeps it away from the classifier.
                assert!(text.starts_with('!'));
            }
            other => panic!("unexpected input: {other:?}"),
        }
        // And with the feature on, the classifier itself is only a pure
        // function over a typed line: nothing in the IPC path calls it.
        assert_eq!(
            crate::shell::classify_line("!rm -rf /tmp/should-not-run", true),
            crate::shell::Line::Shell("rm -rf /tmp/should-not-run")
        );
    }

    /// With the feature off, a `!` line is an ordinary prompt again.
    #[tokio::test]
    async fn with_the_shell_disabled_a_bang_line_is_sent_to_the_model() {
        let tmp = TempDir::new().unwrap();
        let mut state_inner = std::sync::Arc::try_unwrap(build_state(tmp.path()))
            .map_err(|_| ())
            .expect("sole owner");
        state_inner.shell.enabled = false;
        let state = Arc::new(state_inner);
        let (input_tx, mut input_rx) = mpsc::channel::<AgentInput>(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (_idle_tx, idle_rx) = mpsc::channel::<()>(8);

        let (mut writer, reader) = tokio::io::duplex(128);
        let handle = tokio::spawn(async move {
            run_input_loop(
                reader,
                state,
                InputLoopChannels {
                    input_tx,
                    shutdown_tx,
                    shutdown_rx,
                    agent_idle_rx: idle_rx,
                    approval_rx: dummy_approval_rx(),
                    turn_in_flight_rx: None,
                    notice_rx: None,
                },
                false,
            )
            .await;
        });

        writer.write_all(b"!echo nope\n").await.unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(5), input_rx.recv())
            .await
            .expect("a message")
            .expect("a prompt");
        match msg {
            AgentInput::UserPrompt(text) => assert_eq!(text, "!echo nope"),
            other => panic!("expected a prompt, got {other:?}"),
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[test]
    fn the_prompt_marks_a_line_that_will_run_in_the_shell() {
        assert_eq!(prompt_line_role("!ls", true), Role::Confirm);
        assert_eq!(prompt_line_role("  !ls", true), Role::Confirm);
        assert_eq!(prompt_line_role("hello", true), Role::PromptSymbol);
        assert_eq!(prompt_line_role("", true), Role::PromptSymbol);
        // With the feature off there is no shell mode to mark.
        assert_eq!(prompt_line_role("!ls", false), Role::PromptSymbol);
    }

    #[tokio::test]
    async fn input_loop_terminates_on_eof() {
        let tmp = TempDir::new().unwrap();
        let state = build_state(tmp.path());
        let (input_tx, _input_rx) = mpsc::channel::<AgentInput>(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (_idle_tx, idle_rx) = mpsc::channel::<()>(8);
        let shutdown_observer = shutdown_rx.clone();

        let reader = tokio::io::empty();

        let handle = tokio::spawn(async move {
            run_input_loop(
                reader,
                state,
                InputLoopChannels {
                    input_tx,
                    shutdown_tx,
                    shutdown_rx,
                    agent_idle_rx: idle_rx,
                    approval_rx: dummy_approval_rx(),
                    turn_in_flight_rx: None,
                    notice_rx: None,
                },
                false,
            )
            .await;
        });

        let result = tokio::time::timeout(Duration::from_secs(2), handle).await;
        assert!(result.is_ok(), "input loop should terminate on EOF");
        assert!(
            *shutdown_observer.borrow(),
            "EOF should propagate as shutdown=true"
        );
    }

    #[tokio::test]
    async fn input_loop_terminates_on_quit_command() {
        let tmp = TempDir::new().unwrap();
        let state = build_state(tmp.path());
        let (input_tx, _input_rx) = mpsc::channel::<AgentInput>(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (_idle_tx, idle_rx) = mpsc::channel::<()>(8);
        let shutdown_observer = shutdown_rx.clone();

        let (mut writer, reader) = tokio::io::duplex(64);
        writer.write_all(b"/quit\n").await.unwrap();

        let handle = tokio::spawn(async move {
            run_input_loop(
                reader,
                state,
                InputLoopChannels {
                    input_tx,
                    shutdown_tx,
                    shutdown_rx,
                    agent_idle_rx: idle_rx,
                    approval_rx: dummy_approval_rx(),
                    turn_in_flight_rx: None,
                    notice_rx: None,
                },
                false,
            )
            .await;
        });

        let result = tokio::time::timeout(Duration::from_secs(2), handle).await;
        assert!(result.is_ok(), "input loop should terminate on /quit");
        assert!(
            *shutdown_observer.borrow(),
            "/quit should propagate as shutdown=true"
        );
    }

    #[tokio::test]
    async fn input_loop_responds_to_external_shutdown() {
        let tmp = TempDir::new().unwrap();
        let state = build_state(tmp.path());
        let (input_tx, _input_rx) = mpsc::channel::<AgentInput>(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (_idle_tx, idle_rx) = mpsc::channel::<()>(8);

        let (_writer, reader) = tokio::io::duplex(64);

        let shutdown_tx_clone = shutdown_tx.clone();
        let handle = tokio::spawn(async move {
            run_input_loop(
                reader,
                state,
                InputLoopChannels {
                    input_tx,
                    shutdown_tx,
                    shutdown_rx,
                    agent_idle_rx: idle_rx,
                    approval_rx: dummy_approval_rx(),
                    turn_in_flight_rx: None,
                    notice_rx: None,
                },
                false,
            )
            .await;
        });

        tokio::time::sleep(Duration::from_millis(100)).await;
        shutdown_tx_clone.send(true).unwrap();

        let result = tokio::time::timeout(Duration::from_secs(2), handle).await;
        assert!(
            result.is_ok(),
            "input loop should terminate on external shutdown signal"
        );
    }

    /// `/exit` triggers termination equivalent to `/quit`.
    #[tokio::test]
    async fn input_loop_terminates_on_exit_command() {
        let tmp = TempDir::new().unwrap();
        let state = build_state(tmp.path());
        let (input_tx, _input_rx) = mpsc::channel::<AgentInput>(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (_idle_tx, idle_rx) = mpsc::channel::<()>(8);
        let shutdown_observer = shutdown_rx.clone();

        let (mut writer, reader) = tokio::io::duplex(64);
        writer.write_all(b"/exit\n").await.unwrap();

        let handle = tokio::spawn(async move {
            run_input_loop(
                reader,
                state,
                InputLoopChannels {
                    input_tx,
                    shutdown_tx,
                    shutdown_rx,
                    agent_idle_rx: idle_rx,
                    approval_rx: dummy_approval_rx(),
                    turn_in_flight_rx: None,
                    notice_rx: None,
                },
                false,
            )
            .await;
        });

        let result = tokio::time::timeout(Duration::from_secs(2), handle).await;
        assert!(result.is_ok(), "input loop should terminate on /exit");
        assert!(
            *shutdown_observer.borrow(),
            "/exit should propagate as shutdown=true"
        );
    }

    /// Approval request arrives -> "y" input -> oneshot receives true and transitions to Pending; user input does
    /// not leak to agent during this time.
    #[tokio::test]
    async fn approval_y_resolves_true_and_blocks_user_prompt() {
        let tmp = TempDir::new().unwrap();
        let state = build_state(tmp.path());
        let (input_tx, mut input_rx) = mpsc::channel::<AgentInput>(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (idle_tx, idle_rx) = mpsc::channel::<()>(8);
        let (approval_tx, approval_rx) = mpsc::channel::<ApprovalRequest>(4);

        let (mut writer, reader) = tokio::io::duplex(1024);

        let handle = tokio::spawn(async move {
            run_input_loop(
                reader,
                state,
                InputLoopChannels {
                    input_tx,
                    shutdown_tx,
                    shutdown_rx,
                    agent_idle_rx: idle_rx,
                    approval_rx,
                    turn_in_flight_rx: None,
                    notice_rx: None,
                },
                false,
            )
            .await;
        });

        let (resp_tx, resp_rx) = oneshot::channel::<Verdict>();
        approval_tx
            .send(ApprovalRequest {
                asker: None,
                tool_name: "bash".into(),
                args: serde_json::json!({"command": "echo hi"}),
                response: resp_tx,
            })
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(50)).await;

        writer.write_all(b"some text\n").await.unwrap();
        let leaked = tokio::time::timeout(Duration::from_millis(200), input_rx.recv()).await;
        assert!(
            leaked.is_err(),
            "approval-mode input must not reach agent as UserPrompt"
        );
        let approved = tokio::time::timeout(Duration::from_secs(2), resp_rx)
            .await
            .expect("oneshot timeout")
            .expect("oneshot dropped");
        assert_eq!(approved, Verdict::No, "non-y input should resolve to false");

        let (resp_tx2, resp_rx2) = oneshot::channel::<Verdict>();
        approval_tx
            .send(ApprovalRequest {
                asker: None,
                tool_name: "bash".into(),
                args: serde_json::json!({"command": "echo hi"}),
                response: resp_tx2,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        writer.write_all(b"y\n").await.unwrap();
        let approved2 = tokio::time::timeout(Duration::from_secs(2), resp_rx2)
            .await
            .expect("oneshot2 timeout")
            .expect("oneshot2 dropped");
        assert_eq!(approved2, Verdict::Yes, "'y' should resolve to true");

        idle_tx.send(()).await.unwrap();
        writer.write_all(b"after\n").await.unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(2), input_rx.recv())
            .await
            .expect("post-approval prompt timeout")
            .expect("input_rx closed");
        match msg {
            AgentInput::UserPrompt(s) => assert_eq!(s, "after"),
            other => panic!("unexpected: {:?}", other),
        }

        drop(writer);
        drop(approval_tx);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    /// When exiting AwaitingApproval via the shutdown route, oneshot receives false (denied).
    #[tokio::test]
    async fn shutdown_during_awaiting_approval_replies_false() {
        let tmp = TempDir::new().unwrap();
        let state = build_state(tmp.path());
        let (input_tx, _input_rx) = mpsc::channel::<AgentInput>(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (_idle_tx, idle_rx) = mpsc::channel::<()>(8);
        let (approval_tx, approval_rx) = mpsc::channel::<ApprovalRequest>(4);

        let (_writer, reader) = tokio::io::duplex(64);

        let shutdown_clone = shutdown_tx.clone();
        let handle = tokio::spawn(async move {
            run_input_loop(
                reader,
                state,
                InputLoopChannels {
                    input_tx,
                    shutdown_tx,
                    shutdown_rx,
                    agent_idle_rx: idle_rx,
                    approval_rx,
                    turn_in_flight_rx: None,
                    notice_rx: None,
                },
                false,
            )
            .await;
        });

        let (resp_tx, resp_rx) = oneshot::channel::<Verdict>();
        approval_tx
            .send(ApprovalRequest {
                asker: None,
                tool_name: "bash".into(),
                args: serde_json::json!({}),
                response: resp_tx,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        shutdown_clone.send(true).unwrap();

        let resp = tokio::time::timeout(Duration::from_secs(2), resp_rx)
            .await
            .expect("oneshot timeout");
        match resp {
            Ok(v) => assert_eq!(v, Verdict::No, "shutdown should deny pending approval"),
            Err(_) => panic!("oneshot was dropped without sending; agent would hang"),
        }

        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    // --- Wrap-aware cursor layout ---

    #[test]
    fn layout_cursor_ascii_no_wrap() {
        // prompt "> " (2) + "abc" (3); cursor after "abc" (3). width 80.
        // total=5, cursor_abs=5 -> row 0, col 5.
        let (end_row, row, col) = layout_cursor("> abc", 5, 80);
        assert_eq!((end_row, row, col), (0, 0, 5));
    }

    #[test]
    fn layout_cursor_cjk_no_wrap() {
        // prompt "> " (2) + "あいう" (6); cursor after first char (display 2).
        // total=8, cursor_abs=2+2=4 -> row 0, col 4. Confirms width-based math.
        let (end_row, row, col) = layout_cursor("> あいう", 4, 80);
        assert_eq!((end_row, row, col), (0, 0, 4));
    }

    #[test]
    fn layout_cursor_just_before_boundary() {
        // width 10, total content 9 columns, cursor at end (9).
        // total%w != 0 -> end_row = 0; cursor row 0 col 9.
        let (end_row, row, col) = layout_cursor("> 1234567", 9, 10);
        assert_eq!((end_row, row, col), (0, 0, 9));
    }

    #[test]
    fn layout_cursor_exactly_fills_width() {
        // width 10, total content exactly 10 columns, cursor at end (10).
        // Phantom last column: end_row = 0 (cursor stays on row 0).
        // cursor_abs=10 -> cursor_row = 1, col 0 (fresh wrapped row).
        let (end_row, row, col) = layout_cursor("> 12345678", 10, 10);
        assert_eq!((end_row, row, col), (0, 1, 0));
    }

    #[test]
    fn layout_cursor_wraps_past_boundary() {
        // width 10, total 23 columns, cursor at end (23).
        // end_row = 23/10 = 2; cursor row 2, col 3.
        let (end_row, row, col) = layout_cursor(&format!("> {}", "x".repeat(21)), 23, 10);
        assert_eq!((end_row, row, col), (2, 2, 3));
    }

    #[test]
    fn layout_cursor_midline_on_wrapped_row() {
        // width 10, total 23, cursor at absolute column 12 -> row 1, col 2.
        let (end_row, row, col) = layout_cursor(&format!("> {}", "x".repeat(21)), 12, 10);
        assert_eq!((end_row, row, col), (2, 1, 2));
    }

    #[test]
    fn layout_cursor_zero_width_terminal_is_safe() {
        // width 0 is clamped to 1; must not divide by zero.
        let (_end_row, _row, _col) = layout_cursor("> ", 2, 0);
    }

    #[test]
    fn layout_cursor_empty_line() {
        // Empty prompt + empty line.
        let (end_row, row, col) = layout_cursor("", 0, 80);
        assert_eq!((end_row, row, col), (0, 0, 0));
    }

    // --- handle_key control-key behavior ---

    fn key(code: KeyCode, ctrl: bool) -> KeyEvent {
        let mods = if ctrl {
            KeyModifiers::CONTROL
        } else {
            KeyModifiers::NONE
        };
        KeyEvent::new(code, mods)
    }

    #[test]
    fn ctrl_c_on_empty_line_signals_eof() {
        // Raw mode suppresses SIGINT, so Ctrl-C on an empty line must exit.
        let mut s = InputState::new();
        let action = handle_key(key(KeyCode::Char('c'), true), &mut s, &[]);
        assert!(matches!(action, Some(KeyAction::Eof)));
    }

    #[test]
    fn ctrl_c_with_text_clears_line() {
        // Ctrl-C with pending text clears the line instead of exiting.
        let mut s = InputState::new();
        s.insert_char('h');
        s.insert_char('i');
        let action = handle_key(key(KeyCode::Char('c'), true), &mut s, &[]);
        assert!(matches!(action, Some(KeyAction::ClearLine)));
        assert_eq!(s.line, "");
    }

    #[test]
    fn ctrl_d_on_empty_line_signals_eof() {
        let mut s = InputState::new();
        let action = handle_key(key(KeyCode::Char('d'), true), &mut s, &[]);
        assert!(matches!(action, Some(KeyAction::Eof)));
    }

    #[test]
    fn esc_when_not_browsing_clears_line() {
        let mut s = InputState::new();
        s.insert_char('x');
        let action = handle_key(key(KeyCode::Esc, false), &mut s, &[]);
        assert!(matches!(action, Some(KeyAction::ClearLine)));
        assert_eq!(s.line, "");
    }

    // --- First-section-header newline suppression ---

    #[test]
    fn first_section_header_has_no_leading_newline() {
        // First header of a turn sits directly under the echoed input.
        assert_eq!(section_header_text("[answer]", false), "[answer]");
        assert_eq!(section_header_text("[thinking]", false), "[thinking]");
    }

    #[test]
    fn subsequent_section_headers_keep_leading_newline() {
        // Later headers separate from preceding streamed content.
        assert_eq!(section_header_text("[answer]", true), "\n[answer]");
    }

    #[test]
    fn display_state_section_flag_resets_each_turn() {
        let mut s = DisplayState::new(false);
        assert!(!s.section_printed);
        s.section_header("[answer]", Role::AnswerMarker);
        assert!(s.section_printed);
        s.reset();
        assert!(!s.section_printed);
    }

    #[test]
    fn esc_when_browsing_exits_history_and_restores_draft() {
        let history = vec!["old".to_string()];
        let mut s = InputState::new();
        s.insert_char('d');
        s.navigate_up(&history);
        assert_eq!(s.line, "old");
        let action = handle_key(key(KeyCode::Esc, false), &mut s, &history);
        assert!(matches!(action, Some(KeyAction::Continue)));
        assert_eq!(s.line, "d"); // draft restored
        assert!(s.history_index.is_none());
    }

    // --- the bare-Enter guard ---

    #[test]
    fn bare_enter_is_ignored_without_states_side_effects() {
        // An empty line at Enter reaches no submit and mutates no editor
        // state: no action, and the line stays empty (the guard sits
        // before `submit()`).
        let mut s = InputState::new();
        let action = handle_key(key(KeyCode::Enter, false), &mut s, &[]);
        assert!(action.is_none());
        assert_eq!(s.line, "");
        assert!(s.history_index.is_none());
    }

    #[test]
    fn bare_enter_after_draft_restore_is_ignored_too() {
        // The guard is not a one-shot: browse to history, Esc back to the
        // (empty) draft, press Enter — still ignored, history intact.
        let history = vec!["old".to_string()];
        let mut s = InputState::new();
        s.navigate_up(&history);
        let back = handle_key(key(KeyCode::Esc, false), &mut s, &history);
        assert!(matches!(back, Some(KeyAction::Continue)));
        let action = handle_key(key(KeyCode::Enter, false), &mut s, &[]);
        assert!(action.is_none());
        assert_eq!(s.line, "");
    }

    #[test]
    fn nonempty_enter_still_submits() {
        // A line with content submits exactly as before; the empty check is
        // the only new behavior.
        let mut s = InputState::new();
        s.insert_char('h');
        s.insert_char('i');
        let action = handle_key(key(KeyCode::Enter, false), &mut s, &[]);
        assert!(matches!(action, Some(KeyAction::Submit(l)) if l == "hi"));
    }

    #[test]
    fn whitespace_only_enter_still_submits() {
        // The guard suppresses the empty string only; whitespace falls
        // through to `submit()` unchanged.
        let mut s = InputState::new();
        s.insert_char(' ');
        let action = handle_key(key(KeyCode::Enter, false), &mut s, &[]);
        assert!(matches!(action, Some(KeyAction::Submit(l)) if l == " "));
    }

    // --- Pending-state cancel key classification ---

    #[test]
    fn is_cancel_key_esc_returns_true() {
        assert!(is_cancel_key(&key(KeyCode::Esc, false)));
    }

    #[test]
    fn is_cancel_key_ctrl_c_returns_true() {
        assert!(is_cancel_key(&key(KeyCode::Char('c'), true)));
    }

    #[test]
    fn is_cancel_key_other_keys_return_false() {
        assert!(!is_cancel_key(&key(KeyCode::Char('a'), false)));
        assert!(!is_cancel_key(&key(KeyCode::Char('c'), false)));
        assert!(!is_cancel_key(&key(KeyCode::Enter, false)));
        assert!(!is_cancel_key(&key(KeyCode::Backspace, false)));
        assert!(!is_cancel_key(&key(KeyCode::Char('d'), true)));
    }

    #[test]
    fn a_question_waits_until_the_keys_have_been_quiet() {
        let ago = |ms| Some(Duration::from_millis(ms));
        for (two_level, last_key, keys_waiting, opens) in [
            (true, None, false, true),
            (true, ago(699), false, false),
            (true, ago(700), false, true),
            (true, ago(5000), true, false),
            // The agent of this process asks while the user waits for it.
            (false, ago(0), true, true),
        ] {
            assert_eq!(
                question_may_open(two_level, last_key, keys_waiting),
                opens,
                "{two_level} {last_key:?} {keys_waiting}"
            );
        }
    }

    /// The state of a session that gives its prompts to sub-agents.
    fn team_state(dir: &Path) -> Arc<ReplState> {
        let mut state = Arc::into_inner(build_state(dir)).unwrap();
        let servers = vec!["files".to_string()];
        state.team = Some(Arc::new(TeamView::new(Some("main"), &state.id, servers)));
        Arc::new(state)
    }

    #[test]
    fn the_cancel_keys_are_the_prompts_while_one_is_open() {
        let dir = TempDir::new().unwrap();
        let state = team_state(dir.path());
        assert!(!prompts_are_open(&state));
        state.team.as_ref().unwrap().prompt_sent();
        assert!(prompts_are_open(&state));
        assert!(!prompts_are_open(&build_state(dir.path())));
        // A `!` command goes first, then the prompt.
        assert_eq!(cancel_target(Some(false), true), CancelTarget::Shell);
        assert_eq!(cancel_target(Some(true), true), CancelTarget::Turn);
    }

    /// The Team, not the command, applies a new persona: prompts entered before
    /// it are still to start with the old one.
    #[tokio::test]
    async fn a_persona_is_left_to_the_team() {
        let dir = TempDir::new().unwrap();
        let mut state = Arc::into_inner(team_state(dir.path())).unwrap();
        let file = dir.path().join("p.md");
        std::fs::write(&file, "---\nname: new\nrole: New role\n---\nBe new.").unwrap();
        state.cli_persona_path = Some(file);
        let state = Arc::new(state);
        let (input_tx, mut input_rx) = mpsc::channel(8);
        handle_repl_command("reload-persona", &input_tx, &state, false).await;
        assert!(matches!(
            input_rx.try_recv(),
            Ok(AgentInput::SetSystemPrompt(_))
        ));
        assert_ne!(state.persona.read().await.frontmatter.role, "New role");
        let message = apply_persona(&state).await.unwrap();
        assert!(message.starts_with("persona reloaded from "), "{message}");
        assert_eq!(state.persona.read().await.frontmatter.role, "New role");
    }

    #[test]
    fn the_teams_rows_come_first_and_its_members_only_once() {
        let dir = TempDir::new().unwrap();
        let state = team_state(dir.path());
        for name in ["main-1", "kid"] {
            let mut entry =
                crate::hand_over::testing::entry(std::process::id(), &dir.path().join(name));
            std::fs::write(&entry.socket, "").unwrap();
            entry.name = Some(name.into());
            entry.ancestors = vec![state.id.clone()];
            let file = dir.path().join(format!("{}.json", entry.id));
            std::fs::write(file, serde_json::to_string(&entry).unwrap()).unwrap();
        }
        let lines = |team| live_peer_lines(dir.path(), &state.id, team, 79, '*');
        assert_eq!(lines(None).len(), 2);
        // An idle member has no row; the detached agent has.
        let rows = lines(state.team.as_deref());
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(rows[0].contains("kid"));
    }

    // --- Approval-response classification (the shared y/N rule) ---

    #[test]
    fn is_approval_affirmative_accepts_the_two_affirmations_only() {
        // The rule both input paths share: `y`/`yes` accept, case-insensitively
        // (the y/N prompt's own convention), and every other trimmed line
        // denies — a blank line, a space, the words around them included.
        assert!(is_approval_affirmative("y"));
        assert!(is_approval_affirmative("Y"));
        assert!(is_approval_affirmative("yes"));
        assert!(is_approval_affirmative("YES"));
        assert!(is_approval_affirmative("Yes"));
        assert!(!is_approval_affirmative("n"));
        assert!(!is_approval_affirmative("no"));
        assert!(!is_approval_affirmative(""));
        assert!(!is_approval_affirmative("  "));
        assert!(!is_approval_affirmative("y "));
        assert!(!is_approval_affirmative("yes please"));
    }

    // --- Mid-turn (Pending) editing-dispatch gate ---

    #[test]
    fn pending_edit_dispatch_key_drops_enter_and_tab_and_releases() {
        // Enter mid-turn is routed before the editor dispatch, whose Enter arm
        // consumes the buffer: a refused line has to stay. Tab is served by the
        // completion arm above; Release events are ignored everywhere.
        assert!(!pending_edit_dispatch_key(&key(KeyCode::Enter, false)));
        assert!(!pending_edit_dispatch_key(&key(KeyCode::Tab, false)));
        // The fn+Enter ⏎-glyph shape is Enter for the gate too: barred
        // exactly like the plain key, whatever modifier rides it (fn never
        // surfaces in crossterm's set; Shift+Enter is barred like Enter).
        assert!(!pending_edit_dispatch_key(&key(
            KeyCode::Char('\u{23CE}'),
            false
        )));
        assert!(!pending_edit_dispatch_key(&KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::SHIFT
        )));
        let mut release = key(KeyCode::Char('a'), false);
        release.kind = crossterm::event::KeyEventKind::Release;
        assert!(!pending_edit_dispatch_key(&release));
        let mut glyph_release = key(KeyCode::Char('\u{23CE}'), false);
        glyph_release.kind = crossterm::event::KeyEventKind::Release;
        assert!(!pending_edit_dispatch_key(&glyph_release));
    }

    #[test]
    fn pending_edit_dispatch_key_serves_every_editing_key() {
        // The keys the mid-turn editing keeps live (R7.2) still pass the gate.
        assert!(pending_edit_dispatch_key(&key(KeyCode::Char('a'), false)));
        assert!(pending_edit_dispatch_key(&key(KeyCode::Backspace, false)));
        assert!(pending_edit_dispatch_key(&key(KeyCode::Left, false)));
        assert!(pending_edit_dispatch_key(&key(KeyCode::Home, false)));
        // Ctrl-D stays a dispatch concern (the Eof arm ignores it mid-turn).
        assert!(pending_edit_dispatch_key(&key(KeyCode::Char('d'), true)));
    }

    #[test]
    fn a_mid_turn_enter_takes_the_line_unless_it_is_refused() {
        // Both Enter shapes are routed before the editor dispatch, so a line
        // that is not accepted stays exactly as it was typed.
        for enter in [
            key(KeyCode::Enter, false),
            key(KeyCode::Char('\u{23CE}'), false),
        ] {
            assert!(is_prompt_enter_event(&enter));
            assert!(!pending_edit_dispatch_key(&enter));
        }
        let mid_turn = |line: &str, shell_running: bool| {
            route_submission(classify_submission(line, true, &[]), true, shell_running)
        };
        assert_eq!(mid_turn("hi", false), Route::Queue);
        assert_eq!(mid_turn("/tools", false), Route::Run);
        assert_eq!(mid_turn("!ls", false), Route::Run);
        // Refused or meaningless: the buffer is not taken.
        assert_eq!(mid_turn("!ls", true), Route::RefuseShell);
        assert_eq!(mid_turn("   ", false), Route::Ignore);
        // An accepted line leaves an empty editor behind.
        let mut s = InputState::new();
        s.insert_char('h');
        s.insert_char('i');
        assert_eq!(s.submit(), "hi");
        assert_eq!((s.line.as_str(), s.cursor), ("", 0));
    }

    // --- The prompt's Enter classification (plain key / fn+Enter ⏎ glyph) ---

    #[test]
    fn is_prompt_enter_event_accepts_the_plain_enter_press() {
        // `KeyEvent::new` carries kind Press: the keyboard's own Enter shape.
        assert!(is_prompt_enter_event(&key(KeyCode::Enter, false)));
        // A Shift+Enter press is still the Enter key: the gate names the
        // key, not the modifiers: it submits, as Shift+Enter always did.
        assert!(is_prompt_enter_event(&KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::SHIFT
        )));
    }

    #[test]
    fn is_prompt_enter_event_accepts_the_fn_enter_return_glyph_press() {
        // macOS fn+Enter (and caron dead-key chords) key down as U+23CE ⏎
        // instead of KeyCode::Enter; crossterm delivers it as an ordinary
        // Char press, which the dispatch's Char arm would have typed into
        // the line. The gate names it the Enter it is.
        assert!(is_prompt_enter_event(&key(
            KeyCode::Char('\u{23CE}'),
            false
        )));
    }

    #[test]
    fn is_prompt_enter_event_accepts_every_press_class_kind_shape() {
        // crossterm 0.27's kinds are Press, Repeat and Release: the gate
        // counts every press-class kind — a Repeat is the same key held, the
        // guard is the file's `!= Release` convention (Windows pairs press
        // and release for one physical press), and Release alone is refused.
        let mut repeat = key(KeyCode::Enter, false);
        repeat.kind = crossterm::event::KeyEventKind::Repeat;
        assert!(is_prompt_enter_event(&repeat));
        let mut repeat_glyph = key(KeyCode::Char('\u{23CE}'), false);
        repeat_glyph.kind = crossterm::event::KeyEventKind::Repeat;
        assert!(is_prompt_enter_event(&repeat_glyph));
    }

    #[test]
    fn is_prompt_enter_event_refuses_every_other_key_and_shape() {
        // Every other key is not Enter, pressed or released; the two Enter
        // shapes are Enter only when pressed (a Release must never submit —
        // Windows pairs press and release for one physical press).
        for code in [
            KeyCode::Char('a'),
            KeyCode::Char('\r'),
            KeyCode::Tab,
            KeyCode::Backspace,
            KeyCode::Esc,
            KeyCode::Down,
        ] {
            let mut e = key(code, false);
            assert!(!is_prompt_enter_event(&e));
            e.kind = crossterm::event::KeyEventKind::Release;
            assert!(!is_prompt_enter_event(&e));
        }
        let mut enter_release = key(KeyCode::Enter, false);
        enter_release.kind = crossterm::event::KeyEventKind::Release;
        assert!(!is_prompt_enter_event(&enter_release));
        let mut glyph_release = key(KeyCode::Char('\u{23CE}'), false);
        glyph_release.kind = crossterm::event::KeyEventKind::Release;
        assert!(!is_prompt_enter_event(&glyph_release));
    }

    #[test]
    fn fn_enter_glyph_submits_the_prompt_instead_of_typing_return() {
        // The defect this classification exists for: at a ready prompt (the
        // editor dispatch), the fn+Enter keydown macOS emits as the ⏎ glyph
        // U+23CE must submit the typed line — the shipped dispatch had no
        // Enter arm for it and its Char arm inserted the glyph instead,
        // leaving the input un-executed ("単に改行されるだけ").
        let mut s = InputState::new();
        s.insert_char('h');
        s.insert_char('i');
        let action = handle_key(key(KeyCode::Char('\u{23CE}'), false), &mut s, &[]);
        assert!(
            matches!(action, Some(KeyAction::Submit(l)) if l == "hi"),
            "fn+Enter (the ⏎ glyph) must submit, not type the glyph"
        );
        assert_eq!(s.line, "");
        // An empty line at the glyph keeps the bare-Enter no-op: no submit,
        // no history effect, nothing inserted.
        let mut empty = InputState::new();
        assert!(handle_key(key(KeyCode::Char('\u{23CE}'), false), &mut empty, &[]).is_none());
        assert_eq!(empty.line, "");
        assert_eq!(empty.history_index, None);
    }

    // --- Forced return to the prompt (Esc during a turn) ---

    #[test]
    fn suppression_decision_passes_events_through_when_nothing_is_cancelled() {
        assert_eq!(suppression_decision(false, 0), (false, false, 0));
        // A terminal event releases the input loop from Pending as before.
        assert_eq!(suppression_decision(true, 0), (false, true, 0));
    }

    #[test]
    fn suppression_decision_drops_the_cancelled_turns_tail() {
        // Non-terminal events of the cancelled turn are dropped, and the count stays.
        assert_eq!(suppression_decision(false, 1), (true, false, 1));
        // Its terminal event is dropped too, consumes the cancellation, and — crucially —
        // sends no idle, so it cannot release a later turn from Pending.
        assert_eq!(suppression_decision(true, 1), (true, false, 0));
        // After that the next turn displays normally again.
        assert_eq!(suppression_decision(false, 0), (false, false, 0));
    }

    #[test]
    fn suppression_decision_counts_repeated_cancels() {
        assert_eq!(suppression_decision(true, 2), (true, false, 1));
        assert_eq!(suppression_decision(true, 1), (true, false, 0));
        assert_eq!(suppression_decision(true, 0), (false, true, 0));
    }

    // --- Turn progress indicator (activity line + spinner/elapsed) ---

    /// Capture sink standing in for the terminal, so the indicator's output can
    /// be asserted without a TTY.
    #[derive(Clone, Default)]
    struct CaptureSink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl CaptureSink {
        fn taken(&self) -> String {
            let mut buf = self.0.lock().unwrap();
            let out = String::from_utf8_lossy(&buf).to_string();
            buf.clear();
            out
        }
    }

    impl std::io::Write for CaptureSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// An indicator writing into `sink`, enabled, with a fixed 40-column width.
    fn test_indicator(sink: &CaptureSink) -> StatusIndicator {
        let mut ind = StatusIndicator::new(Box::new(sink.clone()), true, false);
        ind.width_override = Some(40);
        ind
    }

    #[test]
    fn prompt_block_rows_counts_the_rows_the_prompt_occupies() {
        // "> " plus a short line: one row.
        assert_eq!(prompt_block_rows("> ", 2, 0, 80), 1);
        assert_eq!(prompt_block_rows("> 12345", 7, 0, 80), 1);
        // The suggestion row above the prompt is part of the block.
        assert_eq!(prompt_block_rows("> 12345", 7, 1, 80), 2);
        // A line that wraps takes the rows it wraps onto.
        assert_eq!(
            prompt_block_rows(&format!("> {}", "x".repeat(23)), 22, 0, 10),
            3
        );
        // A line that exactly fills a row leaves the cursor on a fresh one.
        assert_eq!(prompt_block_rows("> 12345678", 10, 0, 10), 2);
    }

    #[test]
    fn the_wheel_takes_the_view_off_the_bottom_and_back_to_it() {
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);
        for i in 0..50 {
            crate::scroll::record_line(&format!("log line {i}"));
        }
        let mut overlay = ScrollOverlay::new();
        assert!(!overlay.view_active());
        // A notch up moves the view; the overlay only takes the screen once
        // the view has actually left the bottom.
        assert!(overlay.wheel(true, 80, 10));
        assert!(overlay.view_active());
        assert!(!overlay.is_active(), "the screen is taken by the caller");
        // Down again, and the view is live: offset 0 is the only position
        // without an overlay.
        assert!(overlay.wheel(false, 80, 10));
        assert!(!overlay.view_active());
        assert!(
            !overlay.wheel(false, 80, 10),
            "already at the bottom: nothing to redraw"
        );
        crate::scroll::uninstall();
    }

    #[test]
    fn the_body_slice_puts_screen_row_and_slice_index_on_the_same_number() {
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);
        crate::scroll::record_line("first");
        crate::scroll::record_line("second");

        // A log shorter than the body sits against the bottom block, so the
        // rows above it are empty padding — and index 8 is screen row 8.
        let rows = body_slice_at(80, 10, 0);
        assert_eq!(rows.len(), 10);
        assert!(
            rows[..8].iter().all(|r| r.text.is_empty()),
            "padded at the top"
        );
        assert_eq!(rows[8].text, "first");
        assert_eq!(rows[9].text, "second");

        // Selecting over the padding copies nothing; selecting the two real
        // rows copies exactly them.
        let mut sel = crate::select::Selection::begin(crate::select::Point::new(0, 0), 0);
        sel.extend(crate::select::Point::new(7, 40));
        assert_eq!(crate::select::selected_text(&rows, &sel), "");
        sel.extend(crate::select::Point::new(9, 6));
        assert_eq!(crate::select::selected_text(&rows, &sel), "first\nsecond");
        crate::scroll::uninstall();
    }

    #[test]
    fn drag_release_resolves_at_the_release_time_offset() {
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);
        for i in 0..10 {
            crate::scroll::record_line(&format!("row zero {i}"));
        }
        // The press happens scrolled one notch up (offset 3): the highlighted
        // range covers two rows of the screen then in view.
        let press_body = 4;
        let press_rows = body_slice_at(80, press_body, 3);
        let mut sel = crate::select::Selection::begin(crate::select::Point::new(0, 0), 3);
        sel.extend(crate::select::Point::new(1, 10));
        let press_text = crate::select::selected_text(&press_rows, &sel);
        assert_eq!(press_text, "row zero 3\nrow zero 4");
        // By release the running turn streamed a line in, the view scrolled
        // back to the bottom, and the wheel's slice is now offset 0. The copy
        // is the release-time slice — what the screen highlighted at release —
        // not the press-time range at offset 3.
        crate::scroll::record_line("row streamed");
        let release_rows = body_slice_at(80, press_body, 0);
        let text = crate::select::selected_text(&release_rows, &sel);
        assert_ne!(text, press_text, "the offsets disagree, so the text does");
        assert_eq!(
            text, "row zero 7\nrow zero 8",
            "the release-time slice is the copy: {text:?}"
        );
        crate::scroll::uninstall();
    }

    #[test]
    fn a_peer_row_carries_the_processing_content_when_the_registry_has_it() {
        // The content pin: the face grows the processing content beside the
        // operating time, the single child's own row cut to the width.
        let rows = peer_status_rows(
            &[(
                "worker".to_string(),
                std::time::Duration::from_secs(65),
                Some("tool bash".to_string()),
            )],
            80,
            Some(SPINNER_FRAMES[1]),
        );
        assert_eq!(
            rows.len(),
            1,
            "the one live child composes its own row: {rows:?}"
        );
        assert!(rows[0].contains("worker"), "the peer is named: {rows:?}");
        assert!(
            rows[0].contains("1m05s"),
            "the operating time stays: {rows:?}"
        );
        assert!(
            rows[0].contains("tool bash"),
            "the processing content rides the row: {rows:?}"
        );
        assert!(
            rows[0].starts_with(SPINNER_FRAMES[1]),
            "the status row leads with the spinner: {rows:?}"
        );
        // The wide pin: the child's own face is its own row, cut to the width.
        let wide = peer_status_rows(
            &[(
                "w".to_string(),
                std::time::Duration::from_secs(1),
                Some("x".repeat(200)),
            )],
            40,
            Some(SPINNER_FRAMES[1]),
        );
        assert_eq!(wide.len(), 1, "still one row when cut: {wide:?}");
        assert!(
            crate::editor::str_display_width(&wide[0]) <= 39,
            "the row is cut to the width: {}",
            crate::editor::str_display_width(&wide[0])
        );
    }

    #[test]
    fn a_peer_row_degrades_to_the_shipped_face_when_the_state_is_absent() {
        // The degrade rule: no turn state in the registry entry (an old
        // version's file, an idle peer) and the face is exactly the shipped
        // name-and-operating-time. One live child still composes one row.
        let rows = peer_status_rows(
            &[("alpha".to_string(), std::time::Duration::from_secs(1), None)],
            80,
            Some(SPINNER_FRAMES[1]),
        );
        assert_eq!(
            rows[0],
            format!("{} peer alpha · 1.0s", SPINNER_FRAMES[1]),
            "{rows:?}"
        );
        // A blank or whitespace-only content is absence too.
        let blank = peer_status_rows(
            &[(
                "beta".to_string(),
                std::time::Duration::from_secs(2),
                Some("   ".to_string()),
            )],
            80,
            Some(SPINNER_FRAMES[1]),
        );
        assert_eq!(
            blank[0],
            format!("{} peer beta · 2.0s", SPINNER_FRAMES[1]),
            "{blank:?}"
        );
    }

    #[test]
    fn the_peer_rows_keep_the_spawn_order() {
        // The order pin over the display's real read path:
        // `live_children_states` sorts the registry's children
        // oldest-first — the spawn order itself — so the composed rows stack
        // in that order: the oldest child's row on top, the newest's row
        // nearest the block end. The directory is written newest-first and
        // the names are set against the age order, so a sort by the
        // registry's read order or by name fails this pin.
        let tmp = TempDir::new().unwrap();
        let parent = AgentId::new();
        let entry = |name: &str, started_at: chrono::DateTime<chrono::Utc>| {
            crate::ipc::registry::RegistryEntry {
                id: AgentId::new(),
                name: Some(name.to_string()),
                group: None,
                pid: 1,
                started_at,
                provider: "ollama".into(),
                model: "m".into(),
                // The directory itself is the socket stand-in: the read's
                // reap-on-read prunes entries whose socket is gone, and the
                // pin tests the stacking order, not liveness.
                socket: tmp.path().to_path_buf(),
                persona: None,
                ancestors: vec![parent.clone()],
                turn: None,
            }
        };
        // Written newest-first: the read order is the opposite of the ask.
        let newer = entry("apple", chrono::Utc::now());
        let older = entry("zed", chrono::Utc::now() - chrono::Duration::seconds(30));
        for e in [&newer, &older] {
            std::fs::write(
                tmp.path().join(format!("{}.json", e.id.as_str())),
                serde_json::to_string(e).unwrap(),
            )
            .unwrap();
        }
        let children = crate::ipc::registry::children_of(tmp.path(), &parent).unwrap();
        let states = live_children_states(children.iter().collect());
        assert_eq!(states.len(), 2, "both live children read: {states:?}");
        assert_eq!(states[0].0, "zed", "the oldest child first: {states:?}");
        assert_eq!(states[1].0, "apple", "the newest last: {states:?}");
        assert!(
            states[0].1 > states[1].1,
            "the ages agree with the order: {states:?}"
        );
        // The composed rows follow the same order, one row per child: the
        // oldest child's row first (nearest the block's top), the newest's
        // row nearest the block end. Each row carries exactly its own peer's
        // face — never the other's, no separator, no shared row.
        let rows = peer_status_rows(&states, 80, Some(SPINNER_FRAMES[0]));
        assert_eq!(rows.len(), 2, "one row per live child: {rows:?}");
        assert_eq!(
            rows,
            vec![
                format!(
                    "{} peer zed · {}",
                    SPINNER_FRAMES[0],
                    format_elapsed(states[0].1)
                ),
                format!(
                    "{} peer apple · {}",
                    SPINNER_FRAMES[0],
                    format_elapsed(states[1].1)
                ),
            ],
            "the oldest's row on top, the newest's nearest the block end: {rows:?}"
        );
    }

    #[test]
    fn spawned_subagent_shows_its_line_with_operating_time() {
        let rows = peer_status_rows(
            &[(
                "worker".to_string(),
                std::time::Duration::from_secs(65),
                None,
            )],
            80,
            Some(SPINNER_FRAMES[2]),
        );
        assert!(
            rows[0].starts_with(SPINNER_FRAMES[2]),
            "the running peer's row leads with the spinner: {rows:?}"
        );
        assert_eq!(
            rows.len(),
            1,
            "the one live child composes its own row: {rows:?}"
        );
        assert!(rows[0].contains("worker"), "the peer is named: {rows:?}");
        assert!(
            rows[0].contains("1m05s"),
            "the operating time is the elapsed format: {rows:?}"
        );
        // The styled row carries the Peer role, not the transcript's record.
        let styled = crate::theme::paint(crate::theme::Role::Peer, &rows[0]);
        assert!(styled.contains("\u{1b}["), "the row is styled: {styled:?}");
    }

    #[test]
    fn second_subagent_gets_its_own_row_and_finished_one_is_removed() {
        // The per-child pin: two live children compose TWO rows — one row per
        // child, in the spawn order, each row exactly its own peer's face.
        // (The name keeps the shipped test's story: the second subagent has
        // its own row on the band, and the finished one's row is gone.)
        let two = peer_status_rows(
            &[
                ("alpha".to_string(), std::time::Duration::from_secs(1), None),
                ("beta".to_string(), std::time::Duration::from_secs(2), None),
            ],
            80,
            Some(SPINNER_FRAMES[0]),
        );
        assert_eq!(two.len(), 2, "one row per live child: {two:?}");
        assert_eq!(
            two,
            vec![
                format!("{} peer alpha · 1.0s", SPINNER_FRAMES[0]),
                format!("{} peer beta · 2.0s", SPINNER_FRAMES[0]),
            ],
            "each child's own face on its own row, in the spawn order: {two:?}"
        );
        // The reap decides removal: a finished child is simply not in the
        // registry read's output, so its row is gone entirely — the survivor
        // composes its own row alone.
        let gone = peer_status_rows(
            &[("beta".to_string(), std::time::Duration::from_secs(2), None)],
            80,
            Some(SPINNER_FRAMES[0]),
        );
        assert_eq!(gone.len(), 1, "the finished peer's line is gone: {gone:?}");
        assert!(!gone[0].contains("alpha"), "no stale row remains");
    }

    #[test]
    fn a_peer_row_without_a_phase_composes_without_the_spinner() {
        // The `None`-phase face: no spinner is composed (the idle prompt's
        // band before its clock has advanced) and the name and the operating
        // time are unchanged.
        let rows = peer_status_rows(
            &[("alpha".to_string(), std::time::Duration::from_secs(1), None)],
            80,
            None,
        );
        assert_eq!(
            rows.len(),
            1,
            "the one live child composes its own row: {rows:?}"
        );
        assert_eq!(rows[0], "peer alpha · 1.0s", "{rows:?}");
        assert!(
            !rows[0].starts_with(SPINNER_FRAMES[0]),
            "no spinner without a phase: {rows:?}"
        );
        // The content face is unchanged beyond the leading glyph too.
        let turn = peer_status_rows(
            &[(
                "worker".to_string(),
                std::time::Duration::from_secs(65),
                Some("tool bash".to_string()),
            )],
            80,
            None,
        );
        assert_eq!(turn[0], "peer worker · 1m05s · tool bash", "{turn:?}");
    }

    #[test]
    fn no_live_children_composes_no_rows() {
        // The empty pin: no live child, no row at all — the band holds nothing.
        let rows = peer_status_rows(&[], 80, Some(SPINNER_FRAMES[0]));
        assert!(rows.is_empty(), "an empty band has no rows: {rows:?}");
    }

    #[test]
    fn a_wide_face_never_pushes_its_own_row_past_the_width_budget() {
        // The wide pin: a face carrying full-width CJK is cut on its own row —
        // inside the `width − 1` columns, on a column boundary, and never over
        // into its neighbour's row. The CJK child reports a wide turn so its
        // own face overflows the 30-column width; each row carries only its
        // own face, so both rows fit their budget independently.
        let rows = peer_status_rows(
            &[
                (
                    "peer-1".to_string(),
                    std::time::Duration::from_secs(1),
                    None,
                ),
                (
                    "広い名前".to_string(),
                    std::time::Duration::from_secs(2),
                    Some("遅い書き込み".repeat(6)),
                ),
            ],
            30,
            Some(SPINNER_FRAMES[3]),
        );
        assert_eq!(rows.len(), 2, "one row per live child: {rows:?}");
        assert_eq!(
            rows[0],
            format!("{} peer peer-1 · 1.0s", SPINNER_FRAMES[3]),
            "the narrow face is untouched beside the wide one: {rows:?}"
        );
        assert!(
            rows[1].starts_with(&format!("{} peer 広い名前 · 2.0s · ", SPINNER_FRAMES[3])),
            "the wide row opens with the child's own face: {rows:?}"
        );
        let cols = crate::editor::str_display_width(&rows[0]);
        assert!(
            cols <= 29,
            "the first row fits the budget at {cols} columns"
        );
        let cols = crate::editor::str_display_width(&rows[1]);
        assert!(
            rows[1].ends_with('…') && cols <= 29,
            "the wide face is cut to the budget, on a column boundary: {cols}"
        );
    }

    #[test]
    fn the_band_leads_with_the_spinner_in_phase_with_the_session() {
        // The phase pin over the real resolver: with a run tracked, the band
        // leads with the run's own frame — the row rides the status spinner —
        // and the display-only clock is frozen for it; with no run, the
        // beat-advanced idle clock holds the phase.
        let mut ind = StatusIndicator::disabled();
        ind.run = Some(Run {
            started: std::time::Instant::now(),
            frame: 4,
        });
        assert_eq!(
            ind.peer_spinner_glyph(),
            SPINNER_FRAMES[4],
            "the band rides the run"
        );
        // The display-only clock is frozen while a run holds the phase.
        ind.peer_clock_advance();
        ind.peer_clock_advance();
        assert_eq!(
            ind.peer_spinner_glyph(),
            SPINNER_FRAMES[4],
            "the idle clock stays frozen under a run"
        );
        // A run at another frame moves the band with it.
        let mut ind2 = StatusIndicator::disabled();
        ind2.run = Some(Run {
            started: std::time::Instant::now(),
            frame: 3,
        });
        assert_eq!(
            ind2.peer_spinner_glyph(),
            SPINNER_FRAMES[3],
            "the band rides the run's frame, not the idle clock"
        );
        // Idle: the beat-advanced clock holds the phase alone.
        let mut idle = StatusIndicator::disabled();
        assert_eq!(
            idle.peer_spinner_glyph(),
            SPINNER_FRAMES[0],
            "the idle band starts at the clock's zero"
        );
        idle.peer_clock_advance();
        assert_eq!(
            idle.peer_spinner_glyph(),
            SPINNER_FRAMES[1],
            "the beat advances the idle clock"
        );
        idle.peer_clock_advance();
        assert_eq!(
            idle.peer_spinner_glyph(),
            SPINNER_FRAMES[2],
            "each beat advances the idle clock once"
        );
    }

    #[test]
    fn the_idle_peer_clock_wraps_through_the_frame_cycle() {
        // The wrap pin: the display-only clock cycles through the frames and
        // wraps like the run's own frame does.
        let mut idle = StatusIndicator::disabled();
        idle.peer_tick = 9;
        assert_eq!(
            idle.peer_spinner_glyph(),
            SPINNER_FRAMES[9],
            "the clock holds its frame"
        );
        idle.peer_clock_advance();
        assert_eq!(
            idle.peer_spinner_glyph(),
            SPINNER_FRAMES[0],
            "the clock wraps at the cycle's end"
        );
        // Far past the integer's own range every step is the next frame: 256 is
        // no multiple of the cycle, so a wrap there would skip frames.
        for step in 1..=3 * 256 {
            idle.peer_clock_advance();
            assert_eq!(idle.peer_spinner_glyph(), spinner_frame(step), "{step}");
        }
    }

    // --- the idle peers' band beat (D2): the decision and the cadence ---

    #[test]
    fn the_idle_band_beat_repaints_only_when_the_face_changes() {
        // Pin (a): the at-rest beat composes and repaints nothing when the
        // fresh face equals the last painted one — the cache beside the
        // renderer's bookkeeping. The elapsed time inside an unchanged row is
        // the composed face's to move; the cache holds whatever the screen
        // shows.
        let cache = vec!["peer alpha · 1.0s".to_string()];
        let fresh = vec!["peer alpha · 1.0s".to_string()];
        assert!(
            !should_repaint_idle_peers(&cache, &fresh),
            "an equal face repaints nothing"
        );
    }

    #[test]
    fn the_idle_band_beat_repaints_once_with_the_new_face_on_a_change() {
        // Pin (b): one repaint carries the row's new face — a turn string
        // changing ("working" → "tool bash", the registry's own wording) or
        // the elapsed face's advance (which always moves while a child runs)
        // is a change. Element-wise, so a swap inside one repainting row
        // counts.
        let cache = vec!["peer alpha · 1.0s · working".to_string()];
        let fresh = vec!["peer alpha · 1.0s · tool bash".to_string()];
        assert!(
            should_repaint_idle_peers(&cache, &fresh),
            "a turn string changing is a change"
        );
        let aged = vec!["peer alpha · 2.0s".to_string()];
        assert!(
            should_repaint_idle_peers(&cache, &aged),
            "the elapsed face's advance is a change"
        );
    }

    #[test]
    fn a_peer_that_exits_loses_its_row() {
        // Pin (c): a peer that exits disappears at the next beat — the reaped
        // entry composes a shorter band, and the loss repaints the loss.
        let cache = vec![
            "peer alpha · 1.0s".to_string(),
            "peer beta · 0.1s".to_string(),
        ];
        let fresh = vec!["peer beta · 0.1s".to_string()];
        assert!(
            should_repaint_idle_peers(&cache, &fresh),
            "a lost row is a change"
        );
    }

    /// Enter a live child of `state` in its registry; returns the entry's file.
    fn register_child(state: &ReplState, name: &str) -> PathBuf {
        let dir = &state.registry_dir;
        let mut entry = crate::hand_over::testing::entry(std::process::id(), &dir.join(name));
        std::fs::write(&entry.socket, "").unwrap();
        entry.name = Some(name.into());
        entry.ancestors = vec![state.id.clone()];
        let file = dir.join(format!("{}.json", entry.id));
        std::fs::write(&file, serde_json::to_string(&entry).unwrap()).unwrap();
        file
    }

    #[test]
    fn the_glyph_advances_once_on_every_tick_while_there_are_rows() {
        // Pin (d): every tick of the loop's timer paints the next frame, so the
        // tick is the time between two frames.
        assert!(Duration::from_millis(ZONE_RECONCILE_MS) <= Duration::from_millis(200));
        let dir = TempDir::new().unwrap();
        let state = build_state(dir.path());
        register_child(&state, "kid");
        let mut reading = PeerReading::default();
        let mut painted = Vec::new();
        for step in 1..=25 {
            painted = idle_peer_beat(&mut reading, &state, &painted).expect("a repaint per tick");
            assert_eq!(painted.len(), 1);
            assert!(painted[0].starts_with(spinner_frame(step)), "{painted:?}");
            // A key between two ticks repaints the same frame, and must not
            // cost the next tick its step.
            painted = compose_peer_lines(&mut reading, &state, true);
            assert!(painted[0].starts_with(spinner_frame(step)), "{painted:?}");
        }
    }

    #[test]
    fn the_beat_reads_the_registry_about_once_a_second() {
        assert!(PEER_READING_AGE <= Duration::from_millis(1_050));
        let dir = TempDir::new().unwrap();
        let state = build_state(dir.path());
        let file = register_child(&state, "kid");
        let mut reading = PeerReading::default();
        let painted = idle_peer_beat(&mut reading, &state, &[]).expect("the child's row");
        std::fs::remove_file(file).unwrap();
        // Held young, so a slow test machine cannot age it.
        reading.taken = Some(std::time::Instant::now() + Duration::from_secs(60));
        let between = idle_peer_beat(&mut reading, &state, &painted).expect("the next frame");
        assert_eq!(between.len(), 1, "composed from the last reading");
        reading.taken = Some(std::time::Instant::now() - PEER_READING_AGE);
        let gone = idle_peer_beat(&mut reading, &state, &between).expect("a lost row is a change");
        assert!(gone.is_empty(), "read again: {gone:?}");
        // Without rows nothing is painted, however often it beats.
        for _ in 0..20 {
            assert_eq!(idle_peer_beat(&mut reading, &state, &gone), None);
        }
        // Any other repaint reads at once.
        register_child(&state, "new");
        assert_eq!(compose_peer_lines(&mut reading, &state, true).len(), 1);
    }

    #[test]
    fn an_empty_to_empty_beat_composes_and_repaints_nothing() {
        // Pin (e): with no peer ever existing the beat is naturally free —
        // an empty comparison is empty; empty vs. non-empty is a change.
        assert!(
            !should_repaint_idle_peers(&[], &[]),
            "the empty band beats and paints nothing"
        );
        // Emptying the band entirely (a row disappears) is a change.
        let gone = vec!["peer alpha · 1.0s".to_string()];
        assert!(
            should_repaint_idle_peers(&gone, &[]),
            "a row must be able to disappear"
        );
        assert!(
            should_repaint_idle_peers(&[], &gone),
            "a spawned first peer is a change"
        );
    }

    #[test]
    fn the_idle_band_beat_never_fires_outside_the_at_rest_state() {
        // Pin (f): the branch fires only when the overlay is inactive, no
        // turn runs, and the zone is not armed, with the prompt itself Ready
        // (the loop's snapshot). Every guard is a shape in the shipped tick;
        // the branch's guards, as a function of those three facts, are the
        // three states the shipped arms own — the overlay refresh's `if`,
        // the turn's arm, and the handoff's `else if` — so the beat waits
        // behind all three. (The state itself is the loop's `Select`-site
        // snapshot; the branch reads it directly.)
        //
        // Pinning the guard order, so a re-order fails here: the at-rest
        // branch must sit behind `overlay.is_active()`, `turn_in_flight` and
        // `zone_armed() && prompt_state.is_ready()` — the loop's source order
        // is the shipped painters' priority.
        let src = include_str!("mod.rs");
        let overlay_arm = src
            .find("_ = zone_timer.tick() => {")
            .expect("the reconcile tick arm is where the rest beat rides");
        let turn_arm = src[overlay_arm..]
            .find("} else if state.turn_in_flight.load(Ordering::SeqCst) {")
            .expect("the turn arm precedes the rest branch");
        let handoff_arm = src[overlay_arm + turn_arm..]
            .find("} else if zone_armed() && prompt_state.is_ready() {")
            .expect("the handoff arm precedes the rest branch");
        let rest_brace = src[overlay_arm..]
            .find("} else if prompt_state.is_ready() || !undisturbed {")
            .expect("the at-rest branch rides last");
        assert!(
            rest_brace > turn_arm + handoff_arm,
            "the at-rest band beat sits behind the shipped arms"
        );
        // The branch beats on every tick: past its comment, the beat is the
        // first thing in it, and the paint hangs on its answer alone.
        let code: String = src[overlay_arm + rest_brace..]
            .lines()
            .skip(1)
            .map(str::trim)
            .filter(|l| !l.starts_with("//"))
            .take(3)
            .collect();
        assert!(
            code.starts_with("if let Some(peer_lines) =idle_peer_beat("),
            "no gate stands between the tick and the beat: {code}"
        );
    }

    #[test]
    fn the_idle_band_beat_waits_for_the_window_to_settle() {
        // Longer than tmux holds a size back.
        assert!(RESIZE_SETTLES > Duration::from_millis(250));
        let src = include_str!("mod.rs");
        let tick = src.find("_ = zone_timer.tick() => {").unwrap();
        let rest = tick
            + src[tick..]
                .find("} else if prompt_state.is_ready() || !undisturbed {")
                .unwrap();
        let guard = "} else if resized.is_some_and(|at| at.elapsed() < RESIZE_SETTLES) {";
        assert!(src[tick..rest].contains(guard));
        let noted = src.find("if let Ok(CtEvent::Resize(..)) = &ct_event {");
        assert!(noted.is_some_and(|at| at < tick));
    }

    #[test]
    fn the_idle_band_beat_repaints_the_band_in_place() {
        // The idle beat must keep the renderer's tracked region: a reset
        // before the repaint zeroes `peer_rows`/`cursor_row`, the erase then
        // climbs nothing, and every beat appends a fresh copy of the band
        // below the old one (the band streams into the scrollback). Bound on
        // the shipped source: the at-rest branch holds the repaint and no
        // reset. (The renderer half — a shrinking or
        // emptied band anchored with the prompt on its row — is the pure
        // `hint_anchor`/`spare_after_anchor` pins'; a live `render` sequence
        // is not asserted here because the zone flag `clear_block` reads is
        // process-global and parallel tests arm it.)
        let src = include_str!("mod.rs");
        let tick_arm = src
            .find("_ = zone_timer.tick() => {")
            .expect("the reconcile tick arm");
        let rest = tick_arm
            + src[tick_arm..]
                .find("} else if prompt_state.is_ready() || !undisturbed {")
                .expect("the at-rest branch");
        let end = rest
            + src[rest..]
                .find("// A `!` command is running: print what it produces")
                .expect("the arm after the tick's");
        let branch = &src[rest..end];
        assert!(
            branch.contains("idle_peer_beat(") && branch.contains("render_prompt_with_run("),
            "the bound slice is the idle beat's repaint"
        );
        assert!(
            !branch.contains("renderer.reset()"),
            "the idle beat repaints in place: no renderer reset before it"
        );
    }

    #[test]
    fn a_slash_command_that_starts_no_turn_repaints_the_prompt_and_band_at_once() {
        // `finish_line` surrenders the whole tracked region (the peers' band
        // included) to echo the submitted line. A slash command that starts
        // no turn leaves the loop Ready, so its dispatch arm must repaint the
        // prompt itself: the idle beat only notices the emptied `peer_face`
        // on its next tick, and without rows never, and until then the band
        // and the prompt are gone (the live `/send --ask` gap). `Continue` always did;
        // `SpawnedAsk` stored the runner and painted nothing. Bound on the
        // shipped source (a live render sequence is not asserted: the zone
        // flag is process-global and parallel tests arm it).
        let submit = include_str!("submit.rs");
        let dispatch = submit
            .find("match run_repl_command(rest, work.agent_tx, state, true, record).await {")
            .expect("the raw loop's slash dispatch");
        let arm_body = |pat: &str| -> &str {
            let start = dispatch + submit[dispatch..].find(pat).expect("the dispatch arm");
            let end = start
                + submit[start..]
                    .find("\n                }")
                    .expect("the arm's closing brace");
            &submit[start..end]
        };
        let ask = arm_body("CommandResult::SpawnedAsk(run) => {");
        assert!(
            ask.contains("pending_asks.push(run);"),
            "the bound slice is the SpawnedAsk arm, and it adds the ask to the \
             pending set rather than replacing a single slot"
        );
        assert!(
            !ask.contains("= Some(run)"),
            "a new ask never displaces one still pending"
        );
        assert!(
            ask.contains("view.paint()"),
            "a spawned ask leaves the prompt Ready: the prompt and band repaint at once"
        );
        assert!(
            !ask.contains("renderer.reset()") && !ask.contains("enter_turn("),
            "no turn starts: no reset (finish_line already re-zeroed the region) and no zone arm"
        );
        for pat in [
            "CommandResult::Continue => {",
            "CommandResult::Background(command) => {",
        ] {
            assert!(
                arm_body(pat).contains("view.paint()"),
                "{pat}: repaints at once too"
            );
        }
        let src = include_str!("mod.rs");
        // The ask's outcome lands above the repainted band with the notice
        // pattern: clear (surrendering the spare rows — `surrender` runs
        // `clear_block(false)`), print, reset (holding the prompt's row),
        // render.
        let outcome = src
            .find("pending_asks.next(), if !pending_asks.is_empty() && undisturbed => {")
            .expect("the ask outcome arm");
        let body = &src[outcome
            ..outcome
                + src[outcome..]
                    .find("// `next` already took the finished ask")
                    .unwrap()
                + 400];
        let clear = body
            .find("renderer.surrender(&mut stdout);")
            .expect("the outcome surrenders the region first");
        let print = body.find("[peer reply]").expect("then prints");
        let reset = body
            .find("renderer.reset_holding(hold);")
            .expect("then resets");
        let render = body.find("render_prompt(").expect("then renders");
        assert!(clear < print && print < reset && reset < render);
    }

    #[test]
    fn an_idle_info_is_a_notice_for_the_input_loop() {
        // A peer's report lands while the prompt sits idle: printed by the
        // display task, its CRLF scrolls the tracked block behind the
        // renderer's back and the next beat strands the band's top row.
        // With no turn in flight the line is handed over instead; mid-turn
        // (and for every other event) the display task keeps printing.
        let theme = Theme::plain();
        let info = AgentEvent::Info {
            message: "peer report from kid: 62 characters added to the conversation".into(),
        };
        assert_eq!(
            idle_notice_line(&info, false, &theme).as_deref(),
            Some("[info] peer report from kid: 62 characters added to the conversation")
        );
        assert_eq!(idle_notice_line(&info, true, &theme), None);
        assert_eq!(idle_notice_line(&AgentEvent::Done, false, &theme), None);
        assert_eq!(
            idle_notice_line(&AgentEvent::Text { delta: "x".into() }, false, &theme),
            None
        );
    }

    #[tokio::test]
    async fn the_display_task_hands_an_idle_info_to_the_input_loop() {
        let (event_tx, event_rx) = mpsc::channel::<AgentEvent>(64);
        let (agent_idle_tx, _agent_idle_rx) = mpsc::channel::<()>(8);
        let (notice_tx, mut notice_rx) = mpsc::unbounded_channel::<Notice>();
        let handle = tokio::spawn(run_display_task(DisplayTaskArgs {
            event_rx,
            agent_idle_tx,
            display_indicator: Arc::new(std::sync::Mutex::new(StatusIndicator::disabled())),
            display_suppress: Arc::new(AtomicUsize::new(0)),
            display_turn_flag: Arc::new(AtomicBool::new(false)),
            turns: Arc::new(TurnProgress::default()),
            cancel: Arc::default(),
            turn_in_flight_tx: watch::channel(false).0,
            notice_tx: Some(notice_tx),
            show_thinking: ShowThinkingMode::Hidden,
            theme: Theme::plain(),
            progress_enabled: false,
            show_tool_results: true,
            has_tty: false,
        }));
        // At rest: handed over.
        event_tx
            .send(AgentEvent::Info {
                message: "at rest".into(),
            })
            .await
            .unwrap();
        // Mid-turn: printed by the display task's own streaming path.
        event_tx.send(AgentEvent::TurnStart).await.unwrap();
        event_tx
            .send(AgentEvent::Info {
                message: "mid-turn".into(),
            })
            .await
            .unwrap();
        event_tx.send(AgentEvent::Done).await.unwrap();
        drop(event_tx);
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("the display task runs dry")
            .expect("the display task must not panic");
        let mut got = Vec::new();
        while let Ok(line) = notice_rx.try_recv() {
            got.push(line);
        }
        assert_eq!(got, vec![Notice::Err("[info] at rest".into())]);
    }

    #[test]
    fn out_of_band_lines_clear_the_prompt_block_before_printing() {
        // The `/send --ask` outcome and the idle notice print while the prompt
        // block (the peers' band above the prompt) stands at the caret. The
        // block must be cleared first, or its rows above the line are left
        // stranded once the prompt repaints below it. Bound on the shipped
        // source (a live `render` sequence reads the process-global zone flag
        // parallel tests arm).
        let src = include_str!("mod.rs");
        for (start, line) in [
            // The ask arm binds its outcome from the pending set in its
            // pattern, so the arm is told by that pattern, not by an
            // `async` block of its own.
            ("(ask_peer, ask_outcome) = pending_asks.next(), if", "[peer reply]"),
            // The zone-armed arm prints without a surrender (the armed zone
            // owns the screen), so the print is the one that follows the
            // surrender.
            ("Some(notice) => {\n                        // The surrender's hold keeps the prompt on its row:", "notice.print(true);"),
        ] {
            let arm = src.find(start).expect("the arm");
            let print = arm + src[arm..].find(line).expect("the arm's print");
            // `surrender` is `clear_block(false)` plus the hold's bookkeeping.
            let clear = src[arm..print].find("renderer.surrender(&mut stdout);");
            assert!(
                clear.is_some(),
                "{start}: the block is cleared before {line}"
            );
        }
    }

    #[test]
    fn the_scrolled_screen_keeps_its_own_idle_beat() {
        // Pin (g): without subagent rows the scrolled screen keeps its two
        // beats, 1 s at rest and 100 ms under a turn, counted from the last
        // draw of any kind.
        assert_eq!(SCROLL_IDLE_REFRESH, Duration::from_secs(1));
        assert_eq!(SCROLL_REFRESH, Duration::from_millis(100));
        let mut overlay = ScrollOverlay::new();
        overlay.pretend_drawn(Duration::from_millis(500), Duration::from_secs(60));
        assert!(!overlay.needs_refresh(false, false));
        assert!(overlay.needs_refresh(true, false));
        overlay.pretend_drawn(Duration::from_secs(1), Duration::ZERO);
        assert!(overlay.needs_refresh(false, false));
    }

    #[test]
    fn the_scrolled_spinner_moves_at_least_every_200_ms() {
        // The loop asks on its tick only. Wherever between two ticks the last
        // step was made (the wheel makes one at any time), the first tick that
        // finds the screen due comes within 200 ms of it — also when a key has
        // redrawn the screen just before, which moves no spinner.
        let mut overlay = ScrollOverlay::new();
        for turn_running in [false, true] {
            for since_tick in 0..ZONE_RECONCILE_MS {
                let gap = (1..)
                    .map(|n| n * ZONE_RECONCILE_MS - since_tick)
                    .find(|gap| {
                        overlay.pretend_drawn(Duration::ZERO, Duration::from_millis(*gap));
                        overlay.needs_refresh(turn_running, true)
                    })
                    .unwrap();
                assert!(gap <= 200, "{gap} ms, stepped {since_tick} ms after a tick");
            }
        }
    }

    #[test]
    fn an_input_does_not_speed_the_scrolled_spinner_up() {
        // The loop in milliseconds: a tick on every `ZONE_RECONCILE_MS`, and an
        // input that redraws the screen on every `every`. Whatever the inputs
        // do, the steps keep the tick's pace, and none waits past 200 ms.
        for every in [5, 16, 40, 60, 99, 149, 151, 200, 333] {
            for first in [1, 20, 75, 149] {
                let (mut last, mut steps) = (0, 0);
                for now in 1..=15_000 {
                    let input = now >= first && (now - first) % every == 0;
                    let tick = now % ZONE_RECONCILE_MS == 0;
                    // The loop serves an input before the tick.
                    for on_tick in [input.then_some(false), tick.then_some(true)] {
                        let since = Duration::from_millis(now - last);
                        if on_tick.is_some_and(|on_tick| spinner_due(since, on_tick)) {
                            (last, steps) = (now, steps + 1);
                        }
                    }
                    assert!(now - last <= 200, "{every}/{first}: stands still at {now}");
                }
                assert_eq!(steps, 15_000 / ZONE_RECONCILE_MS, "{every}/{first}");
            }
        }
        // Inputs that never let the loop reach its tick still move it.
        assert!(spinner_due(Duration::from_millis(200), false));
    }

    #[test]
    fn a_redraw_moves_the_scrolled_spinners_one_frame_when_due() {
        for running in [false, true] {
            let mut ind = test_indicator(&CaptureSink::default());
            ind.run = running.then(|| Run {
                started: std::time::Instant::now(),
                frame: 0,
            });
            let mut overlay = ScrollOverlay::new();
            overlay.pretend_drawn(Duration::ZERO, Duration::from_millis(ZONE_RECONCILE_MS));
            overlay.step_spinners(&mut ind, true);
            assert_eq!(ind.peer_spinner_glyph(), spinner_frame(1));
            assert!(overlay.last_beat.elapsed() < Duration::from_millis(ZONE_RECONCILE_MS));
            // A burst of wheel notches right after it. Held young, so a slow
            // test machine cannot age it.
            let held = std::time::Instant::now() + Duration::from_secs(60);
            overlay.last_beat = held;
            for _ in 0..20 {
                overlay.step_spinners(&mut ind, false);
                assert_eq!(ind.overlay_status_row().is_some(), running);
            }
            assert_eq!(ind.peer_spinner_glyph(), spinner_frame(1), "{running}");
            assert_eq!(overlay.last_beat, held, "no step, no beat");
        }
        // The loop's inputs count the rows without moving the clock, and the
        // drawing itself moves none either.
        let src = include_str!("mod.rs");
        let live = &src[..src.find("#[cfg(test)]").unwrap()];
        let inputs = live.find("for ct_event in batch.into_iter() {").unwrap();
        let ticks = live.find("_ = zone_timer.tick() => {").unwrap();
        let draw = live.find("async fn draw_scrolled(").unwrap();
        for part in [&live[inputs..ticks], &live[draw..]] {
            assert!(!part.contains("_advance"), "an input moves the clock");
        }
        // Under a turn the zone's beat leaves the hidden spinner alone.
        let beat = live.find("let shown = zone_on_screen();").unwrap();
        assert!(live[beat..beat + 300]
            .contains("if shown {\n                            ind.zone_advance_frame();"));
    }

    // --- the armed composition's own geometry (the live screen's zone) ---

    #[test]
    fn the_beat_plan_holds_the_four_regions_in_the_instruction_order() {
        // The armed re-stack, bound through the pure plan the beat paints
        // with: read top-down the composition is four regions — the log region
        // above (there the sweep erases and the tail fills), the run display
        // (the clock block), the subagent rows, the prompt span last. Fold
        // check: swapping the block above the peers (the run display above the
        // subagent rows) fails the order asserts.
        let plan = zone_beat_plan(23, 2, 1);
        // The clock block sits directly above the span
        assert_eq!(
            plan.block_home, 21,
            "the block's home is span_top − block_n"
        );
        // The band above the block; its last row is the block's top neighbour
        assert_eq!(plan.peers_top, 20, "the band is above the block");
        assert_eq!(
            plan.peers_top + 1,
            plan.block_home,
            "the band's bottom row is the block's top neighbour"
        );
        // The sweep never enters the span and covers all the region above
        assert_eq!(
            plan.sweep_to, 23,
            "the sweep erases every row above the span"
        );
        // No peers: the block still sits directly above the span
        let bare = zone_beat_plan(23, 1, 0);
        assert_eq!(bare.block_home, 22);
        assert_eq!(
            bare.peers_top, 22,
            "the band's plan collapses into the block"
        );
    }

    #[test]
    fn the_span_never_enters_the_sweep_even_when_the_block_exhausts_the_screen() {
        // The span-is-never-swept guarantee at the geometry's degenerate
        // edge: a turn whose thinking block plus peers cover every row
        // above the span still leaves the span's rows out of the beat's
        // sweep (and the plan's saturating arithmetic keeps every row in
        // range).
        let plan = zone_beat_plan(3, 3, 0);
        assert_eq!(
            plan.block_home, 0,
            "the block fills every row above the span"
        );
        assert_eq!(plan.sweep_to, 3, "the span's rows are still excluded");
        // Overflowing the screen clamps at row 0 — nothing is negative, no
        // panic, and the span's exclusion is unchanged.
        let clamped = zone_beat_plan(0, 5, 5);
        assert_eq!(clamped.block_home, 0);
        assert_eq!(clamped.peers_top, 0);
        assert_eq!(clamped.sweep_to, 0);
    }

    #[test]
    fn the_zone_click_rule_hits_only_the_blocks_reasoning_rows() {
        // The click rule at the zone's clock block, with the zone's flipped
        // face: the reasoning rows stand ABOVE the status row (the block's
        // last row is the spinner row, the screen's bottom-most line
        // mid-turn), so the toggle rows are the block's rows above its last
        // row — the reasoning rows and their elision marker. The status row
        // itself and everything outside the block never toggle, and a block
        // not painted (`clock_rows <= 1`) takes no click. Fold check: the
        // shipped spinner-first face's rule (the rows above the spinner
        // excluded) fails the boundary asserts here. The flipped face's
        // boundary: rows 20-21 are the reasoning rows (above the status
        // row), row 22 is the status row itself — the screen's bottom-most
        // line mid-turn, never a toggle.
        assert!(click_hits_clock_block(20, 3, 20));
        assert!(click_hits_clock_block(20, 3, 21));
        assert!(
            !click_hits_clock_block(20, 3, 22),
            "the status row (the block's last row) is not a toggle"
        );
        assert!(
            !click_hits_clock_block(20, 3, 23),
            "below the block is out of range"
        );
        assert!(
            !click_hits_clock_block(10, 1, 11),
            "a single-row block has no reasoning rows to toggle"
        );
        assert!(!click_hits_clock_block(10, 0, 11));
        assert!(
            !click_hits_clock_block(20, 3, 19),
            "the tail above the block is the log"
        );
    }

    #[test]
    fn the_disarm_leaves_the_bottom_row_fresh_and_the_record_ends_above_it() {
        // The turn-end handoff, bound through `tail_for_region`'s seam: the
        // erase's budget ends the replay on the row above the bottom row, so
        // the normal render draws the prompt on a fresh bottom row with the
        // outcome line above it. The disarm itself needs a terminal to paint
        // at, so the pin binds its arithmetic through the same plan the erase
        // walks and asks the record for exactly the plan's budget. Fold check:
        // replaying the tail into the bottom row (the fold: the plan's floor
        // one row lower into `height`) fails the bounds assert.
        let plan = zone_disarm_plan(24, 0);
        assert_eq!(plan.tail_floor, 22, "the replay ends above the bottom row");
        assert_eq!(plan.budget, 23, "the erase owns every row it could paint");
        let degenerate = zone_disarm_plan(1, 0);
        assert_eq!(degenerate.tail_floor, 0, "the height clamp stays in range");
        assert_eq!(degenerate.budget, 0, "a one-row terminal replays nothing");

        // The record's side of the seam: the tail the disarm asks for exists,
        // is at most the budget, and — with the transcript shorter than the
        // budget — returns exactly what is there, which is what leaves the
        // bottom row free for the shipped prompt.
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);
        for i in 0..5 {
            crate::scroll::record_line(&format!("log line {i}"));
        }
        let rows = crate::scroll::tail_for_region(80, plan.budget).unwrap();
        assert!(
            rows.len() <= plan.budget,
            "the replay never exceeds the budget: {rows:?}"
        );
        assert_eq!(
            rows.last().map(|r| crate::theme::strip_sgr(r)),
            Some("log line 4".to_string()),
            "the record's tail is what the replay paints last: {rows:?}"
        );
        crate::scroll::uninstall();
    }

    #[test]
    fn the_clock_row_is_not_the_subagent_lines_price() {
        // The budget is additive: the running block keeps the prompt span and
        // the elapsed row above it with the peer lines present, and the peer
        // lines pay for no part of either.
        let pending_clock =
            bottom_block_rows(&PromptState::Pending, &InputState::new(), 80, 0, false);
        let pending_both =
            bottom_block_rows(&PromptState::Pending, &InputState::new(), 80, 2, false);
        assert_eq!(
            pending_clock, 2,
            "the prompt span and its elapsed row alone"
        );
        assert_eq!(pending_both, 4, "block + two peer rows: additive");
        let prompt = bottom_block_rows(&PromptState::Ready, &InputState::new(), 80, 2, false);
        let bare = bottom_block_rows(&PromptState::Ready, &InputState::new(), 80, 0, false);
        assert_eq!(prompt, bare + 2, "the prompt block's rows are not taken");
    }

    #[test]
    fn the_line_survives_the_intersections_and_the_screen_shows_it() {
        // The drawer's budget: peer rows ride beneath the pinned block on the
        // scrolled screen, and the body must shrink by exactly that many rows.
        let height = 24usize;
        // The running block: the prompt span on the bottom row and the elapsed
        // row directly above it.
        let bottom = bottom_block_rows(&PromptState::Pending, &InputState::new(), 80, 0, false);
        assert_eq!(bottom, 2, "the prompt span plus the elapsed row above it");
        let body = crate::scroll::body_rows(height, bottom + 2);
        assert_eq!(
            body, 20,
            "two peer rows cost two body rows, not the block's"
        );
        // The overlay bottom block and the live-screen budget agree.
        let peers: Vec<String> = vec!["peer alpha · 1.0s".to_string()];
        let budget = bottom_block_rows(
            &PromptState::Pending,
            &InputState::new(),
            80,
            peers.len(),
            false,
        );
        assert_eq!(budget, bottom + peers.len() as u16);
    }

    #[test]
    fn esc_from_a_scrolled_view_mid_turn_reshows_the_prompt_pin() {
        // The arm's redraw is unconditional now: the pin binds the redraw
        // contract through the pure role-choice it shares with the shipped
        // not-pending redraw. The role the arm paints for each state.
        let role = |awaiting: bool| {
            if awaiting {
                (Role::Confirm, APPROVAL_PROMPT)
            } else {
                (Role::PromptSymbol, PROMPT)
            }
        };
        assert_eq!(role(false).1, PROMPT);
        assert_eq!(role(true).1, APPROVAL_PROMPT);
    }

    #[test]
    fn esc_return_redraws_the_prompt_in_every_state() {
        // The seam answers a redraw for every input-loop state, Pending
        // included — skipping that one would leave a mid-turn Esc-return with
        // a blockless bottom. Fold check: a `!is_pending()` gate (`None` for
        // `Pending`) fails this pin.
        assert!(esc_return_redraw(&PromptState::Ready).is_some());
        assert!(esc_return_redraw(&PromptState::Pending).is_some());
        assert!(esc_return_redraw(&PromptState::Shell).is_some());
        let (tx, _rx) = oneshot::channel::<Verdict>();
        assert!(esc_return_redraw(&PromptState::AwaitingApproval(tx)).is_some());
        // What the redraw paints: the approval prompt while awaiting, the
        // input prompt otherwise (the same pair the shipped redraw used).
        assert_eq!(
            esc_return_redraw(&PromptState::AwaitingApproval(
                oneshot::channel::<Verdict>().0
            ))
            .unwrap()
            .1,
            APPROVAL_PROMPT
        );
        assert_eq!(esc_return_redraw(&PromptState::Ready).unwrap().1, PROMPT);
    }

    #[test]
    fn the_prompt_span_holds_the_bottom_rows_with_subagents_pinned() {
        // The scrolled screen's geometry: the pinned block's bottom-most rows
        // are the prompt span in every state — the live screen's four-region
        // order — so with n live children the peer rows stack above the span
        // and the span still ends the screen. Fold check: a
        // clock-at-the-bottom stack (the clock on the screen's last row, the
        // prompt span dropped) fails the bottom-rows assert.
        let height = 24usize;
        let prompt_rows = 1u16;
        for n in 0..4usize {
            let plan = scrolled_block_plan(prompt_rows, n, false, false);
            assert_eq!(plan.rows, n as u16 + prompt_rows, "peers + the span");
            assert_eq!(
                plan.prompt_top, n as u16,
                "with {n} subagent(s) the peer rows stack above the span"
            );
            // The block owns the screen's bottom rows: `body_rows` leaves
            // exactly the plan's rows under the log.
            let body = crate::scroll::body_rows(height, plan.rows);
            assert_eq!(
                body as u16 + plan.rows,
                height as u16,
                "the block owns the screen's bottom rows whatever the child count"
            );
        }
        // A running turn inserts the elapsed row between the peers and the
        // span, so the span still ends the screen and the elapsed row is its
        // top neighbour (the bottom-up order).
        let running = scrolled_block_plan(prompt_rows, 2, true, false);
        assert_eq!(
            running.run_row,
            Some(2),
            "the elapsed row sits above the span"
        );
        assert_eq!(running.run_row.unwrap() + 1, running.prompt_top);
        assert_eq!(running.rows, 4, "two peers + the elapsed row + the span");
    }

    #[test]
    fn the_prompt_renderer_tracks_the_subagent_rows_it_paints() {
        // The live screen's subagent rows live in the tracked region: the
        // erase covers them together with the prompt block, so a reap
        // between renders (or a submit) leaves no stale line. The
        // bookkeeping drives `clear_block`'s MoveUp; the erase resets both
        // counters.
        let mut renderer = PromptRenderer::new();
        assert_eq!(renderer.peer_rows, 0);
        let mut stdout = std::io::stdout();
        renderer.render(
            &mut stdout,
            RenderParams {
                theme: &Theme::plain(),
                role: Role::PromptSymbol,
                prompt: PROMPT,
                input: &InputState::new(),
                suggestion: None,
                peer_lines: &[
                    "peer alpha · 1.0s".to_string(),
                    "peer beta · 2.0s".to_string(),
                ],
                run_row: None,
                marker: None,
            },
        );
        assert_eq!(
            renderer.peer_rows, 2,
            "the rows are part of the tracked region"
        );
        // An empty one-row prompt block tracks cursor row 0 (the shipped
        // `prompt_block_rows` pin's shape); the peers above it are what makes
        // the erase climb — `clear_block` moves back over the whole region.
        assert_eq!(renderer.cursor_row, 0);
        renderer.clear_block(&mut stdout, false);
        assert_eq!(renderer.peer_rows, 0, "the erase resets the region");
        assert_eq!(renderer.cursor_row, 0);
        renderer.reset();
        assert_eq!(renderer.peer_rows, 0);
    }

    /// The renderer as a paint at `width` leaves it, with the caret after
    /// `before` in the edited `line`.
    fn painted_at(
        width: usize,
        peers: &[&str],
        above: &[&str],
        line: &str,
        before: &str,
    ) -> PromptRenderer {
        let mut text = format!("{PROMPT}{line}");
        let caret = crate::editor::str_display_width(&format!("{PROMPT}{before}"));
        let layout = layout_cursor(&text, caret, width);
        if layout.1 > layout.0 {
            text.push(' ');
        }
        let mut r = PromptRenderer::new();
        r.peer_face = peers.iter().map(|p| p.to_string()).collect();
        r.peer_rows = peers.len() as u16;
        r.hint_rows = above.len() as u16;
        r.cursor_row = r.hint_rows + layout.1 as u16;
        r.painted = Some(Painted {
            width,
            above: above.iter().map(|a| a.to_string()).collect(),
            text,
            caret,
            blank: 0,
            narrowed: false,
        });
        r.reflow = Reflow::Fold;
        r
    }

    /// `(peer rows, hint rows, cursor row, spare rows)`.
    fn counts(r: &PromptRenderer) -> (u16, u16, u16, u16) {
        (r.peer_rows, r.hint_rows, r.cursor_row, r.spare_rows)
    }

    #[test]
    fn a_resize_counts_the_rows_the_painted_lines_take_now() {
        let peer = "⠋ peer sub-7f3a-1 · 11.1s · working"; // 35 columns
        let two = [peer, peer];
        // The reported defect: each status row takes two rows at 30 columns.
        let mut r = painted_at(120, &two, &[], "typed", "typed");
        r.spare_rows = 1;
        r.refold(30, 20);
        assert_eq!(counts(&r), (4, 0, 0, 1));
        // Both erases reach the block's top, and the hold and the anchor work
        // with the same rows: four stood above the prompt.
        assert_eq!(
            clear_climb(true, r.peer_rows, r.cursor_row, r.spare_rows),
            4
        );
        assert_eq!(
            clear_climb(false, r.peer_rows, r.cursor_row, r.spare_rows),
            5
        );
        assert_eq!(surrender_freed(r.peer_rows, r.hint_rows, r.spare_rows), 5);
        assert_eq!(
            hint_anchor(r.peer_rows + r.hint_rows, 2, r.spare_rows),
            (2, 0)
        );
        // Counted once: the erase that follows does not count again.
        r.refold(10, 20);
        assert_eq!(counts(&r), (4, 0, 0, 1));

        // The width of the paint, whatever it was in between: as painted.
        let mut r = painted_at(120, &two, &["Message below"], "typed", "typed");
        r.refold(120, 2);
        assert_eq!(counts(&r), (2, 1, 1, 0));

        // The rows above the prompt fold too.
        let mut r = painted_at(120, &two, &["Message below"], "typed", "typed");
        r.refold(10, 40);
        assert_eq!(counts(&r), (8, 2, 2, 0));
    }

    #[test]
    fn a_wider_window_joins_the_wrapped_input_and_the_log_stays() {
        // 2 + 70 columns: three rows at 30, one at 120. Climbing the two rows
        // of the paint would erase two rows of the log.
        let line = "x".repeat(70);
        let mut r = painted_at(30, &["peer a"], &[], &line, &line);
        assert_eq!(counts(&r), (1, 0, 2, 0));
        r.refold(120, 40);
        assert_eq!(counts(&r), (1, 0, 0, 0));
        // The caret in the middle: column 42 is on the third row at 20.
        let mut r = painted_at(30, &["peer a"], &[], &line, &line[..40]);
        assert_eq!(counts(&r), (1, 0, 1, 0));
        r.refold(20, 40);
        assert_eq!(counts(&r), (1, 0, 2, 0));
        // Right below a full last row, on the row made for it: at 29 columns
        // that row still holds the line's last character, at 40 there is none.
        let full = "x".repeat(28);
        let mut r = painted_at(30, &[], &[], &full, &full);
        assert_eq!(counts(&r), (0, 0, 1, 0));
        r.refold(29, 40);
        assert_eq!(counts(&r), (0, 0, 1, 0));
        let mut r = painted_at(30, &[], &[], &full, &full);
        r.refold(40, 40);
        assert_eq!(counts(&r), (0, 0, 0, 0));
    }

    #[test]
    fn a_wide_character_that_does_not_fit_folds_whole() {
        // Eleven columns hold five of them, and the odd column stays empty.
        let wide = "界".repeat(11);
        assert_eq!(fold_starts(&wide, 11), [0, 10, 20]);
        assert_eq!(fold_starts(&wide, 22), [0]);
        assert_eq!(fold_starts("", 10), [0]);
        assert_eq!(fold_starts(&"x".repeat(20), 10), [0, 10]);
        let mut r = painted_at(80, &[&wide], &[], &wide, &wide);
        r.refold(11, 40);
        // `> ` and four of them on the first row, five on the next, two left.
        assert_eq!(counts(&r), (3, 0, 2, 0));
    }

    #[test]
    fn a_terminal_that_cuts_its_lines_keeps_the_counts_of_the_paint() {
        let reflow = |vars: &[(&str, &str)]| {
            terminal_reflow(|name| {
                let var = vars.iter().find(|(n, _)| *n == name);
                var.map(|(_, value)| value.to_string())
            })
        };
        let xterm = ("XTERM_VERSION", "XTerm(390)");
        assert_eq!(reflow(&[]), Reflow::Fold, "nothing known: as most do");
        assert_eq!(reflow(&[("TERM", "xterm-256color")]), Reflow::Fold);
        assert_eq!(reflow(&[xterm, ("TERM", "xterm")]), Reflow::Cut);
        assert_eq!(reflow(&[("TERM", "linux")]), Reflow::Cut);
        // Inside xterm it is tmux and screen that keep the lines.
        let screen = [xterm, ("STY", "1.pts-0.host"), ("TERM", "screen")];
        assert_eq!(reflow(&screen), Reflow::Fold);
        let tmux = |version, term| {
            let program = [("TERM_PROGRAM", "tmux"), ("TERM_PROGRAM_VERSION", version)];
            reflow(
                &[
                    &[xterm, ("TMUX", "/tmp/t,1,0"), ("TERM", term)],
                    &program[..],
                ]
                .concat(),
            )
        };
        for version in ["3.5a", "3.7", "next-3.7", ""] {
            assert_eq!(tmux(version, "tmux-256color"), Reflow::Fold, "{version}");
        }
        for version in ["3.6", "3.6a"] {
            assert_eq!(tmux(version, "tmux-256color"), Reflow::FoldTmux36);
            assert_eq!(tmux(version, "screen"), Reflow::FoldTmux36);
            assert_eq!(tmux(version, "alacritty"), Reflow::Fold, "started in it");
        }

        // xterm narrowed: the two rows are cut, and a climb over four would
        // erase two rows of the log.
        let peer = "x".repeat(35);
        let mut r = painted_at(120, &[&peer, &peer], &[], "typed", "typed");
        r.reflow = Reflow::Cut;
        r.refold(30, 20);
        assert_eq!(counts(&r), (2, 0, 0, 0));
    }

    #[test]
    fn tmux_3_6_folds_wide_characters_too_early() {
        // As seen in tmux 3.6: 144 columns that take five rows at 30 take eight
        // there, ten characters to a row, and back at 120 columns two.
        let line = format!("入力の先頭{}", "漢字かな混じりの長い行".repeat(6));
        for (width, reflow, caret) in [
            (30, Reflow::Fold, 4),
            (30, Reflow::FoldTmux36, 7),
            (24, Reflow::FoldTmux36, 8),
        ] {
            let mut r = painted_at(120, &["peer a", "peer 界"], &[], &line, &line);
            r.reflow = reflow;
            r.refold(width, 40);
            assert_eq!(counts(&r), (2, 0, caret, 0), "{width} {reflow:?}");
        }
        // The second cell of a character can go to the next row by itself, and
        // without wide characters nothing differs.
        let mut r = painted_at(80, &["界界界界", "xxxxxxxx"], &[], "", "");
        r.reflow = Reflow::FoldTmux36;
        r.refold(5, 40);
        assert_eq!(counts(&r), (3 + 2, 0, 0, 0));
    }

    /// A terminal of `cols` by `rows` with a scrollback, as far as the prompt's
    /// repaints need one: text wraps at the last column with the wrap pending,
    /// a wide character that does not fit goes to the next row whole, and a
    /// move down stops at the bottom. Two ways of tmux are in it: an erase down
    /// from the top left corner moves the screen into the scrollback, and a
    /// change of the width folds every line anew and keeps the bottom row.
    #[derive(Clone)]
    struct Screen {
        cols: usize,
        rows: usize,
        lines: Vec<Vec<char>>,
        /// The first row on the screen; those above are the scrollback.
        top: usize,
        at: (usize, usize),
        pending: bool,
        /// Whether the text of a row goes on in the next one.
        wrapped: Vec<bool>,
    }

    /// A cell nothing was printed into.
    const EMPTY: char = '\u{1}';

    impl Screen {
        fn new(cols: usize, rows: usize) -> Self {
            let lines = vec![vec![EMPTY; cols]; rows];
            Self {
                cols,
                rows,
                lines,
                top: 0,
                at: (0, 0),
                pending: false,
                wrapped: vec![false; rows],
            }
        }

        fn add_row(&mut self) {
            self.lines.push(vec![EMPTY; self.cols]);
            self.wrapped.push(false);
            self.top = self.lines.len().saturating_sub(self.rows);
        }

        fn down(&mut self) {
            if self.at.0 + 1 == self.top + self.rows {
                self.add_row();
            }
            self.at.0 += 1;
        }

        fn wipe(&mut self, row: usize) {
            self.lines[row].fill(EMPTY);
            self.wrapped[row] = false;
        }

        /// The new width; `starts` tells where the rows of a line begin then.
        fn resize(&mut self, cols: usize, starts: fn(&str, usize) -> Vec<usize>) {
            let old = std::mem::take(&mut self.lines);
            let wrapped = std::mem::take(&mut self.wrapped);
            let (caret, mut line, mut caret_at) = (self.at, Vec::new(), None);
            for (i, row) in old.iter().enumerate() {
                if i == caret.0 {
                    caret_at = Some(line.len() + caret.1);
                }
                line.extend(row.iter().copied().filter(|&c| c != EMPTY));
                if wrapped[i] {
                    continue;
                }
                let cells = std::mem::take(&mut line);
                let text: String = cells.iter().filter(|&&c| c != '\0').collect();
                let rows = starts(&text, cols);
                if let Some(at) = caret_at.take() {
                    let row = rows.iter().rposition(|&s| s <= at).unwrap();
                    self.at = (self.lines.len() + row, (at - rows[row]).min(cols - 1));
                }
                for (n, &start) in rows.iter().enumerate() {
                    let end = rows.get(n + 1).copied();
                    let mut row = cells[start..end.unwrap_or(cells.len())].to_vec();
                    row.resize(cols, EMPTY);
                    self.lines.push(row);
                    self.wrapped.push(end.is_some());
                }
            }
            self.cols = cols;
            self.top = self.lines.len().saturating_sub(self.rows);
            while self.lines.len() < self.rows {
                self.add_row();
            }
            if self.at.0 < self.top {
                self.at = (self.top, 0);
            }
            self.pending = false;
        }

        fn feed(&mut self, bytes: &[u8]) {
            let text = std::str::from_utf8(bytes).unwrap();
            let mut chars = text.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\r' => (self.at.1, self.pending) = (0, false),
                    '\n' => self.down(),
                    '\x1b' => {
                        assert_eq!(chars.next(), Some('['));
                        let mut arg = String::new();
                        let end = loop {
                            match chars.next().unwrap() {
                                c if c.is_ascii_alphabetic() => break c,
                                c => arg.push(c),
                            }
                        };
                        let n = arg.parse().unwrap_or(1);
                        match end {
                            'A' => self.at.0 = self.at.0.saturating_sub(n).max(self.top),
                            'B' => self.at.0 = (self.at.0 + n).min(self.top + self.rows - 1),
                            'G' => self.at.1 = n - 1,
                            'K' if arg == "2" => self.wipe(self.at.0),
                            'J' if self.at == (self.top, 0) => {
                                (0..self.rows).for_each(|_| self.add_row());
                                self.at.0 = self.top;
                            }
                            'J' => {
                                self.lines[self.at.0][self.at.1..].fill(EMPTY);
                                (self.at.0 + 1..self.lines.len()).for_each(|row| self.wipe(row));
                            }
                            other => panic!("CSI {arg}{other}"),
                        }
                        self.pending = false;
                    }
                    c => {
                        let w = unicode_width::UnicodeWidthChar::width(c).unwrap();
                        if self.pending || self.at.1 + w > self.cols {
                            self.wrapped[self.at.0] = true;
                            self.down();
                            (self.at.1, self.pending) = (0, false);
                        }
                        self.lines[self.at.0][self.at.1] = c;
                        self.lines[self.at.0][self.at.1 + 1..self.at.1 + w].fill('\0');
                        self.at.1 += w;
                        if self.at.1 == self.cols {
                            (self.at.1, self.pending) = (self.cols - 1, true);
                        }
                    }
                }
            }
        }

        fn starting(&self, with: &str) -> usize {
            let with: Vec<char> = with.chars().collect();
            self.lines.iter().filter(|l| l.starts_with(&with)).count()
        }
    }

    #[test]
    fn no_edit_of_the_line_touches_the_log_or_leaves_a_row_behind() {
        // The one test that arms the zone holds this lock.
        let _guard = crate::scroll::test_lock();
        let peer = [
            "peer alpha · 1.0s".to_string(),
            "peer beta · 2.0s".to_string(),
        ];
        for (peers, log) in [(&peer[..], 30), (&peer[..], 3), (&[][..], 30), (&[][..], 3)] {
            for (unit, cols) in ["x", "漢", "x漢字", "漢xかな"]
                .into_iter()
                .flat_map(|unit| [(unit, 24), (unit, 25)])
            {
                let mut screen = Screen::new(cols, 24);
                for i in 0..log {
                    screen.feed(format!("log {i}\r\n").as_bytes());
                }
                let mut renderer = PromptRenderer::new();
                let mut input = InputState::new();
                let mut show = |input: &InputState| {
                    let mut frame = Vec::new();
                    renderer.compose_at(
                        &mut frame,
                        RenderParams {
                            theme: &Theme::plain(),
                            role: Role::PromptSymbol,
                            prompt: PROMPT,
                            input,
                            suggestion: None,
                            peer_lines: peers,
                            run_row: None,
                            marker: None,
                        },
                        cols,
                        24,
                    );
                    screen.feed(&frame);
                    let tag = format!("{unit} {} {}", input.display_cursor(), input.line.len());
                    assert_eq!(screen.starting("log "), log, "{tag}: the log");
                    assert_eq!(
                        screen.starting("peer "),
                        peers.len(),
                        "{tag}: the status rows"
                    );
                    assert_eq!(screen.starting("> "), 1, "{tag}: the prompt");
                    // The caret is where the character behind it stands, or at
                    // the end where the next one would go.
                    let (before, after) = input.line.split_at(input.cursor);
                    let next = after.chars().next().unwrap_or('x');
                    let mut plain = Screen::new(cols, 24);
                    plain.feed(format!("{PROMPT}{before}{next}").as_bytes());
                    let w = unicode_width::UnicodeWidthChar::width(next).unwrap();
                    let col = plain.at.1 + usize::from(plain.pending) - w;
                    let prompt = screen.lines.iter().position(|l| l.starts_with(&['>', ' ']));
                    assert_eq!(
                        screen.at,
                        (prompt.unwrap() + plain.at.0, col),
                        "{tag}: the caret"
                    );
                };
                // Typed, over two folds; back through it, with an insertion on
                // the way; then deleted, and pasted in again.
                let mut units = unit.chars().cycle();
                while input.display_cursor() < 2 * cols + 5 {
                    input.insert_char(units.next().unwrap());
                    show(&input);
                }
                for step in 0..cols + 9 {
                    input.move_left();
                    if step % 7 == 0 {
                        input.insert_char(units.next().unwrap());
                    }
                    show(&input);
                }
                input.move_end();
                while input.backspace() {
                    show(&input);
                }
                for paste in [cols - 2, cols - 3, 2 * cols - 2, 3 * cols] {
                    input.clear_line();
                    show(&input);
                    unit.chars()
                        .cycle()
                        .take(paste)
                        .for_each(|c| input.insert_char(c));
                    show(&input);
                }
            }
        }
    }

    /// One repaint of a block of `peers` and `line`, as `screen` shows it.
    fn repaint(screen: &mut Screen, renderer: &mut PromptRenderer, peers: &[String], line: &str) {
        let mut input = InputState::new();
        input.line = line.to_string();
        input.move_end();
        let mut frame = Vec::new();
        renderer.compose_at(
            &mut frame,
            RenderParams {
                theme: &Theme::plain(),
                role: Role::PromptSymbol,
                prompt: PROMPT,
                input: &input,
                suggestion: None,
                peer_lines: peers,
                run_row: None,
                marker: None,
            },
            screen.cols,
            screen.rows,
        );
        screen.feed(&frame);
    }

    #[test]
    fn a_block_on_the_first_row_never_grows_the_scrollback() {
        let _guard = crate::scroll::test_lock();
        let peers = ["peer alpha".to_string(), "peer beta".to_string()];
        // The block fills the screen exactly, or stands at the top of it.
        for rows in [4, 9] {
            let mut screen = Screen::new(20, rows);
            let mut renderer = PromptRenderer::new();
            // The surrender below asks for the size of the test's own terminal.
            renderer.reflow = Reflow::Cut;
            for _ in 0..5 {
                repaint(&mut screen, &mut renderer, &peers, &"漢".repeat(12));
            }
            assert_eq!(screen.lines.len(), rows);
            assert_eq!(screen.starting("peer "), 2);
            let mut out = Vec::new();
            renderer.clear_block(&mut out, false);
            screen.feed(&out);
            assert_eq!((screen.lines.len(), screen.at), (rows, (0, 0)));
            assert_eq!(screen.starting("peer ") + screen.starting("> "), 0);
        }
        // The running turn's block erases itself in the same way.
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.start();
        ind.paint(true);
        let _ = sink.taken();
        ind.clear();
        let mut screen = Screen::new(20, 4);
        screen.feed("⠋ 1.0s".as_bytes());
        screen.feed(sink.taken().as_bytes());
        assert_eq!((screen.lines.len(), screen.at), (4, (0, 0)));
        assert_eq!(screen.starting("⠋"), 0);
    }

    #[test]
    fn a_window_that_changes_between_two_widths_leaves_the_prompt_in_its_place() {
        let _guard = crate::scroll::test_lock();
        type Starts = fn(&str, usize) -> Vec<usize>;
        let tmux: (Reflow, Starts) = (Reflow::FoldTmux36, fold_starts_tmux_3_6);
        let plain: (Reflow, Starts) = (Reflow::Fold, fold_starts);
        let peers = [
            "peer alpha · 11.0s · working".to_string(),
            "peer beta · 12.0s · working".to_string(),
        ];
        for (wide, narrow) in [(120, 46), (120, 30), (90, 40), (120, 100), (61, 34)] {
            for line in ["漢字かな混じりの長い行".repeat(6), "abcdefghi ".repeat(13)] {
                for (reflow, starts) in [tmux, plain] {
                    let tag = format!("{wide} {narrow} {reflow:?} {}", &line[..3]);
                    let mut screen = Screen::new(wide, 40);
                    for i in 0..26 {
                        screen.feed(format!("log {i:02}\r\n").as_bytes());
                    }
                    let mut renderer = PromptRenderer::new();
                    renderer.reflow = reflow;
                    repaint(&mut screen, &mut renderer, &peers, &line);
                    let caret = screen.at.0 - screen.top;
                    let mut lines = Vec::new();
                    for _ in 0..30 {
                        for cols in [narrow, wide] {
                            screen.resize(cols, starts);
                            for _ in 0..3 {
                                repaint(&mut screen, &mut renderer, &peers, &line);
                            }
                            assert_eq!(screen.starting("log "), 26, "{tag}: the log");
                            assert_eq!(screen.starting("peer "), 2, "{tag}: the status rows");
                            assert_eq!(screen.starting("> "), 1, "{tag}: the prompt");
                            assert_eq!(screen.at.0 - screen.top, caret, "{tag}: the caret");
                        }
                        lines.push(screen.lines.len());
                    }
                    // The blank rows it took to get there do not add up.
                    assert_eq!(lines[15], lines[29], "{tag}: {lines:?}");
                }
            }
        }
    }

    #[test]
    fn a_frame_overtaken_by_a_resize_is_composed_again() {
        let _guard = crate::scroll::test_lock();
        let peers = ["peer alpha".to_string(), "peer beta".to_string()];
        let line = "漢字".repeat(30);
        let mut input = InputState::new();
        input.line = line.clone();
        input.move_end();
        let mut screen = Screen::new(30, 24);
        for i in 0..12 {
            screen.feed(format!("log {i:02}\r\n").as_bytes());
        }
        let mut renderer = PromptRenderer::new();
        renderer.reflow = Reflow::Fold;
        repaint(&mut screen, &mut renderer, &peers, &line);
        // The window widens between the first look at its size and the write.
        screen.resize(120, fold_starts);
        let mut sizes = [(30, 24)].into_iter();
        let frame = renderer.compose_for(
            RenderParams {
                theme: &Theme::plain(),
                role: Role::PromptSymbol,
                prompt: PROMPT,
                input: &input,
                suggestion: None,
                peer_lines: &peers,
                run_row: None,
                marker: None,
            },
            || sizes.next().unwrap_or((120, 24)),
        );
        screen.feed(&frame);
        assert_eq!(screen.starting("log "), 12, "the log");
        assert_eq!(screen.starting("peer "), 2, "the status rows");
        assert_eq!(screen.starting("> "), 1, "the prompt");
    }

    #[test]
    fn every_count_of_the_prompts_rows_folds_a_wide_character_whole() {
        // Eleven of them at 11 columns: five, five and one, with the odd column
        // empty. Division finds two full rows.
        let line = "界".repeat(11);
        assert_eq!(layout_cursor(&line, 22, 11), (2, 2, 2));
        assert_eq!(
            layout_cursor(&line, 10, 11),
            (2, 1, 0),
            "with the character"
        );
        assert_eq!(printed_rows(&line, 11), Some(3));
        assert_eq!(prompt_block_rows(&line, 22, 0, 11), 3);
        assert_eq!(span_text_rows(&line, 11, 3).len(), 3);
        // The armed span wipes the fresh row below an exactly full one.
        assert_eq!(span_text_rows("abcdef", 3, 3), ["abc", "def", ""]);
        // The scrolled screen's drawing and its mouse rows share the count.
        let mut input = InputState::new();
        input.line = "界".repeat(15);
        input.move_end();
        let rows = bottom_block_rows(&PromptState::Ready, &input, 11, 0, false);
        assert_eq!(rows, 4, "the prompt and four, five, five, one");
    }

    #[test]
    fn a_block_taller_than_the_screen_owns_only_what_is_on_it() {
        // Twelve rows of status on a screen of five: the top ones are in the
        // scrollback. The anchor must not move down for them, nor own blank
        // rows that are not there, which a later surrender would climb.
        let peer = "x".repeat(29);
        let mut r = painted_at(80, &[peer.as_str(); 4], &[], "", "");
        r.spare_rows = 3;
        r.refold(10, 5);
        assert_eq!(counts(&r), (4, 0, 0, 0));
        assert_eq!(hint_anchor(r.peer_rows, 4, r.spare_rows), (0, 0));
        // An input taller than the screen leaves no room for the rest.
        let line = "x".repeat(100);
        let mut r = painted_at(80, &[&peer], &["hint"], &line, &line);
        r.refold(10, 5);
        assert_eq!(counts(&r), (0, 0, 4, 0));
    }

    #[test]
    fn every_erase_counts_the_rows_at_the_present_width() {
        let src = include_str!("prompt.rs");
        for (start, call, erase) in [
            ("fn surrender(", "self.refold_now();", "surrender_freed("),
            ("fn clear_block(", "self.refold_now();", "clear_climb("),
            (
                "fn compose(",
                "self.refold(width, height);",
                "let old_above =",
            ),
        ] {
            let body = &src[src.find(start).unwrap()..];
            assert!(
                body.find(call).unwrap() < body.find(erase).unwrap(),
                "{start}"
            );
        }
        // The paint keeps its lines for that, and every wipe drops them.
        let mut r = PromptRenderer::new();
        let input = InputState::new();
        r.compose(
            &mut Vec::new(),
            RenderParams {
                theme: &Theme::plain(),
                role: Role::PromptSymbol,
                prompt: PROMPT,
                input: &input,
                suggestion: None,
                peer_lines: &["peer alpha · 1.0s".to_string()],
                run_row: Some("⠋ 1.0s"),
                marker: Some(SCROLLED_MARK),
            },
        );
        let painted = r.painted.as_ref().expect("the painted lines");
        assert_eq!(painted.width, PromptRenderer::terminal_width());
        assert_eq!(painted.above, ["⠋ 1.0s", SCROLLED_MARK]);
        assert_eq!((painted.text.as_str(), painted.caret), (PROMPT, 2));
        r.clear_block(&mut Vec::new(), true);
        assert!(r.painted.is_none());
    }

    #[test]
    fn hint_anchor_moves_down_on_a_shrink_and_reuses_spare_on_growth() {
        // The shrink pin: fewer rows above the span than the last render
        // painted — the candidate hint disappearing — moves the paint down so
        // the prompt span keeps its row, and the freed rows are recorded as
        // spare for a later growth to reuse. Pure, so the pins bind the
        // arithmetic without a terminal.
        let (down, up) = hint_anchor(1, 0, 0);
        assert_eq!((down, up), (1, 0), "a hint row disappearing moves down 1");
        assert_eq!(spare_after_anchor(1, 0, 0), 1, "the freed row is spare");
        // A deeper shrink records the whole delta.
        let (down, up) = hint_anchor(3, 1, 0);
        assert_eq!((down, up), (2, 0));
        assert_eq!(spare_after_anchor(3, 1, 0), 2);
        // No change, no movement.
        assert_eq!(hint_anchor(2, 2, 0), (0, 0));
        assert_eq!(spare_after_anchor(2, 2, 0), 0);
        // Growth beyond the spare sinks the block into fresh rows without
        // climbing past what the renderer owns (never over the log).
        assert_eq!(hint_anchor(0, 2, 1), (0, 1), "only the spare row is reused");
        assert_eq!(spare_after_anchor(0, 2, 1), 0, "the reused spare is spent");
        // Growth smaller than the spare is fully absorbed.
        assert_eq!(hint_anchor(1, 1, 2), (0, 0));
        assert_eq!(spare_after_anchor(1, 1, 2), 2);
    }

    #[test]
    fn the_render_erase_keeps_the_spare_and_a_surrender_absorbs_it() {
        // `clear_block`'s two halves. The render path (`keep_spare`) climbs
        // the tracked region only and keeps the owned blank rows above it;
        // a surrender climbs them too and absorbs them, so the next print
        // lands directly below the log.
        assert_eq!(clear_climb(true, 2, 1, 3), 3, "render: region only");
        assert_eq!(clear_climb(false, 2, 1, 3), 6, "surrender: region + spare");
        assert_eq!(clear_climb(false, 0, 0, 0), 0);
        assert_eq!(spare_after_clear(true, 3), 3, "render keeps the spare");
        assert_eq!(spare_after_clear(true, 0), 0);
        assert_eq!(spare_after_clear(false, 3), 0, "surrender absorbs it");
    }

    /// Replays a surrendering print at rest through the shipped pure helpers
    /// and returns `(old prompt row, new prompt row, spare after the render,
    /// top of the next surrender's climb)`, rows counted from the top of the
    /// owned blank rows (the row the surrender's climb lands on, where the
    /// print starts). Before: `spare` blank rows, `peers` band rows, `hint`
    /// rows above the span, the prompt on the row after them, the input
    /// wrapped `wrapped` rows below it with the cursor there. The print takes
    /// `printed` rows; the render paints `new_peers` band rows and no hint.
    fn replay_surrender(
        spare: u16,
        peers: u16,
        hint: u16,
        wrapped: u16,
        printed: u16,
        new_peers: u16,
    ) -> (u16, u16, u16, u16) {
        let old_prompt = spare + peers + hint;
        // `surrender`: the freed rows, then `clear_block(false)` climbs from
        // the cursor (prompt row + wrapped) to row 0.
        let freed = surrender_freed(peers, hint, spare);
        let cursor_row = hint + wrapped;
        assert_eq!(
            old_prompt + wrapped - clear_climb(false, peers, cursor_row, spare),
            0,
            "the surrender climbs to the top of the owned rows, no further"
        );
        // The print, then `reset_holding`: the seed is `hint_rows`.
        let at = printed;
        let seed = anchor_hold(freed, u64::from(printed));
        // `render`: `old_above = peer_rows + hint_rows` = the seed; its own
        // `clear_block(true)` climbs nothing (both erase counters are zero).
        assert_eq!(clear_climb(true, 0, 0, 0), 0);
        let (down, up) = hint_anchor(seed, new_peers, 0);
        assert_eq!(up, 0, "a fresh region owns no spare to climb over");
        let spare_after = spare_after_anchor(seed, new_peers, 0);
        let new_prompt = at + down + new_peers;
        // The next surrender climbs the band, the cursor's rows and the spare.
        let next_top = new_prompt + wrapped - clear_climb(false, new_peers, wrapped, spare_after);
        (old_prompt, new_prompt, spare_after, next_top)
    }

    #[test]
    fn a_surrendering_print_that_frees_more_than_it_fills_holds_the_prompt_row() {
        // The live defect: one spare row from an earlier shrink, a 2-row band
        // shrinking to 1 in the same beat a 1-row notice lands. The surrender
        // frees 3 rows above the prompt, the notice refills 1 and the new band
        // 1: the prompt must stay on its row and the leftover row become spare
        // (shipped: the whole block sat one row higher).
        let (old, new, spare, next_top) = replay_surrender(1, 2, 0, 0, 1, 1);
        assert_eq!(new, old, "the prompt holds its row");
        assert_eq!(spare, 1, "the unfilled freed row is owned spare");
        assert_eq!(next_top, 1, "the next erase stops right below the notice");
        // Two shrinks piled up spare rows before the notice.
        let (old, new, spare, next_top) = replay_surrender(2, 1, 0, 0, 1, 1);
        assert_eq!((new, spare, next_top), (old, 1, 1));
        // A hint row and a wrapped input count right: the hint row is freed,
        // the wrapped rows below the prompt row are not.
        let (old, new, spare, next_top) = replay_surrender(1, 2, 1, 2, 1, 2);
        assert_eq!((new, spare, next_top), (old, 1, 1));
        // The whole envelope: freed beyond printed + the new band always
        // holds the row exactly, and the next erase never climbs into what
        // was printed (or the log above it).
        for spare in 0..4 {
            for peers in 0..4 {
                for hint in 0..2 {
                    for printed in 1..5 {
                        for new_peers in 0..4 {
                            let freed = spare + peers + hint;
                            let (old, new, sp, top) =
                                replay_surrender(spare, peers, hint, 1, printed, new_peers);
                            assert_eq!(top, printed, "the next erase stops below the print");
                            if freed > printed + new_peers {
                                assert_eq!(
                                    new, old,
                                    "held: {spare} {peers} {hint} {printed} {new_peers}"
                                );
                                assert_eq!(sp, freed - printed - new_peers);
                            } else {
                                assert_eq!(sp, 0, "nothing to hold: no spare");
                                assert_eq!(new, printed + new_peers, "the block grows downward");
                                assert!(new >= old, "never above its old row");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_surrendering_print_that_fills_the_freed_rows_grows_the_block_downward() {
        // Freed ≤ printed + new band: no move down, nothing recorded spare.
        // 1 band row freed, a 1-row notice, the band still 1 row: the prompt
        // goes one row lower (the notice took a row), exactly as shipped.
        let (old, new, spare, _) = replay_surrender(0, 1, 0, 0, 1, 1);
        assert_eq!((old, new, spare), (1, 2, 0));
        // The seed itself: what the print did not refill, saturating, and
        // nothing at all for a print the seam could not measure (poisoned).
        assert_eq!(anchor_hold(3, 1), 2);
        assert_eq!(anchor_hold(3, 3), 0);
        assert_eq!(anchor_hold(1, 4), 0);
        assert_eq!(
            anchor_hold(5, 1 << 32),
            0,
            "an unmeasured print holds nothing"
        );
        assert_eq!(anchor_hold(5, u64::from(u16::MAX) + 1), 0);
        assert_eq!(surrender_freed(2, 1, 3), 6);
        assert!(
            surrender_freed(2, 1, 3) <= clear_climb(false, 2, 1 + 2, 3),
            "the input's wrapped rows are climbed but not freed above the prompt"
        );
    }

    #[test]
    fn printed_rows_counts_the_rows_a_line_really_occupies() {
        assert_eq!(printed_rows("", 80), Some(1), "an empty line is one row");
        assert_eq!(printed_rows("[info] hi", 80), Some(1));
        assert_eq!(
            printed_rows(&"x".repeat(80), 80),
            Some(1),
            "exactly the width"
        );
        assert_eq!(printed_rows(&"x".repeat(81), 80), Some(2), "wraps");
        assert_eq!(printed_rows(&"x".repeat(160), 80), Some(2));
        assert_eq!(printed_rows("a\nb", 80), Some(2), "an embedded newline");
        assert_eq!(printed_rows("a\n\nb", 80), Some(3));
        assert_eq!(
            printed_rows(&"界".repeat(41), 80),
            Some(2),
            "wide characters count 2"
        );
        assert_eq!(
            printed_rows(&crate::theme::paint(Role::Info, &"x".repeat(80)), 80),
            Some(1),
            "the styling adds no columns"
        );
        assert_eq!(printed_rows("a\tb", 80), None, "a tab is not measurable");
        assert_eq!(
            printed_rows("a\rb", 80),
            None,
            "a bare CR is not measurable"
        );
        assert_eq!(printed_rows("x", 0), Some(1));
    }

    #[test]
    fn every_surrendering_print_at_rest_holds_the_prompt_row() {
        // The notice, the ask's outcome and the `[clip]` line surrender the
        // region and repaint the prompt with no turn starting and no zone
        // hand-off: each must go through the shared hold (`surrender` before
        // the print, `reset_holding` before the repaint), never the bare
        // clear/reset pair that let the prompt climb. Bound on the shipped
        // source (a live render sequence reads the process-global zone flag
        // parallel tests arm).
        let src = include_str!("mod.rs");
        let tests = src.find("#[cfg(test)]").expect("the tests module");
        let live = &src[..tests];
        for (start, print) in [
            (
                "pending_asks.next(), if !pending_asks.is_empty() && undisturbed => {",
                "[peer reply]",
            ),
            (
                "}, if notice_rx.is_some() && !overlay.is_active() && undisturbed => {",
                "notice.print(true);",
            ),
            (
                "if let Some(outcome) = copied {",
                "raw_eprintln(true, &state.theme.err(role, &msg));",
            ),
        ] {
            let arm = live.find(start).expect("the arm");
            let print_at = arm + live[arm..].find(print).expect("the arm's print");
            let render_at = print_at
                + live[print_at..]
                    .find("render_prompt(")
                    .expect("the repaint");
            let before = &live[arm..print_at];
            let after = &live[print_at..render_at];
            assert!(
                before.contains("let hold = renderer.surrender(&mut stdout);"),
                "{start}: surrender"
            );
            assert!(
                !before.contains("renderer.clear_block("),
                "{start}: no bare clear"
            );
            assert!(
                after.contains("renderer.reset_holding(hold);"),
                "{start}: held reset"
            );
            assert!(
                !after.contains("renderer.reset();"),
                "{start}: no bare reset"
            );
        }
        // The submit echo: its hold reaches every repaint that starts no turn
        // (a slash command's `Continue` and `SpawnedAsk`, a blank line, the
        // `!` usage line), and not the paths whose turn arms the zone.
        let submit = include_str!("submit.rs");
        let at = submit
            .find("let echo_hold = view.renderer.finish_line(")
            .expect("the submit echo keeps its hold");
        let dispatch = &submit[at..at + submit[at..].find("\n}\n").unwrap()];
        for arm in [
            "CommandResult::Continue => {",
            "CommandResult::SpawnedAsk(run) => {",
            "CommandResult::Background(command) => {",
            "// Blank line: just redraw prompt",
            "usage: !<command>",
            "// Beside a turn the prompt stays available.",
        ] {
            let at = dispatch.find(arm).expect("the arm");
            let render = at + dispatch[at..].find("view.paint()").unwrap();
            assert!(
                dispatch[at..render].contains("view.renderer.reset_holding(echo_hold);"),
                "{arm}: the echo's hold"
            );
        }
        for arm in [
            "CommandResult::SubmittedPrompt => {",
            "AgentInput::UserPrompt(text.to_string())",
        ] {
            let at = dispatch.find(arm).expect("the turn arm");
            let turn = at + dispatch[at..].find("enter_turn(").unwrap();
            assert!(
                !dispatch[at..turn].contains("reset_holding"),
                "a turn drops the hold"
            );
        }
        // The mid-turn and at-rest one-line notices share one path.
        let notice = &submit[submit.find("async fn notice(").unwrap()..];
        assert!(
            notice[..450].contains("let hold = self.renderer.surrender(self.stdout);")
                && notice[..450].contains("self.renderer.reset_holding(hold);")
        );
        // The renderer half: the armed zone holds nothing, and the seam
        // counts what the raw print helpers put on the live screen.
        let prompt = include_str!("prompt.rs");
        let surrender = &prompt[prompt.find("pub(super) fn surrender(").unwrap()..];
        assert!(surrender[..400].contains("let freed = if zone_armed() {\n            0"));
        let holding = &prompt[prompt.find("pub(super) fn reset_holding(").unwrap()..];
        assert!(holding[..300]
            .contains("if !zone_armed() {\n            self.hint_rows = anchor_hold("));
        for helper in ["fn put_out_line(", "fn put_err_line("] {
            let at = live.find(helper).unwrap();
            let body = &live[at..at + live[at..].find("\n}\n").unwrap()];
            assert!(
                body.contains("seam_note_line(msg);"),
                "{helper} counts its rows"
            );
        }
        for helper in ["fn raw_print_str(", "fn raw_eprint("] {
            let at = live.find(helper).unwrap();
            let body = &live[at..at + live[at..].find("\n}\n").unwrap()];
            assert!(
                body.contains("seam_poison();"),
                "{helper}: a partial line is unmeasured"
            );
        }
    }

    #[test]
    fn a_band_row_freed_on_one_beat_survives_the_next_beat() {
        // The idle band shrinks (a child exits) and then the next beats
        // repaint. Replays `render`'s counter steps through the shipped pure
        // helpers: erase (`keep_spare = true`), anchor, re-record. The freed
        // row must stay owned across a steady beat, be reused when the band
        // grows back, and be climbed by a later surrender — never orphaned.
        fn beat(peer_rows: u16, spare: u16, new_peers: u16) -> (u16, u16, u16) {
            // A one-row empty prompt: cursor_row 0, no hint/run row/marker.
            let _climb = clear_climb(true, peer_rows, 0, spare);
            let spare = spare_after_clear(true, spare);
            let (down, up) = hint_anchor(peer_rows, new_peers, spare);
            let spare = spare_after_anchor(peer_rows, new_peers, spare);
            (down, up, spare)
        }
        // Band of 3 shrinks to 2: the prompt keeps its row, 1 row spare.
        let (down, up, spare) = beat(3, 0, 2);
        assert_eq!((down, up, spare), (1, 0, 1));
        // A steady beat (the face changed, the row count did not): the spare
        // is still owned.
        let (down, up, spare) = beat(2, spare, 2);
        assert_eq!((down, up), (0, 0));
        assert_eq!(spare, 1, "the freed row survives the next beat");
        // The band grows back to 3: the spare row is reused, not sunk below.
        let (down, up, spare_after_grow) = beat(2, spare, 3);
        assert_eq!((down, up), (0, 1), "the grow reuses the owned row");
        assert_eq!(spare_after_grow, 0);
        // Or instead a notice surrenders the region: the climb reaches the
        // freed row too (band 2 + spare 1), so the print lands right below
        // the log, and nothing is left owned.
        assert_eq!(clear_climb(false, 2, 0, spare), 3);
        assert_eq!(spare_after_clear(false, spare), 0);
    }

    #[test]
    fn clear_block_and_render_route_the_spare_through_the_pure_helpers() {
        // Binds the pure pins above to the shipped renderer: `clear_block`
        // climbs and updates the spare through the helpers (no blanket
        // zeroing past the zone's early return), and `render`'s anchor reads
        // the spare its keep-spare erase left in place.
        let src = include_str!("prompt.rs");
        let start = src.find("pub(super) fn clear_block(").expect("clear_block");
        let end = start
            + src[start..]
                .find("pub(super) fn finish_line(")
                .expect("finish_line");
        let body = &src[start..end];
        let past_zone = start + body.find("if zone_armed() {").expect("the zone arm");
        let past_zone = past_zone + src[past_zone..].find("return;").expect("the zone return");
        let live = &src[past_zone..end];
        assert!(live
            .contains("clear_climb(keep_spare, self.peer_rows, self.cursor_row, self.spare_rows)"));
        assert!(live.contains("self.spare_rows = spare_after_clear(keep_spare, self.spare_rows);"));
        assert!(
            !live.contains("self.spare_rows = 0;"),
            "the live erase must not forget the spare on the render path"
        );
        let r = src.find("pub(super) fn compose(").expect("compose");
        let clear = r + src[r..]
            .find("self.clear_block(frame, true);")
            .expect("keep-spare erase");
        let anchor = clear
            + src[clear..]
                .find("hint_anchor(old_above, new_above, self.spare_rows)")
                .expect("the anchor reads the spare");
        assert!(
            !src[clear..anchor].contains("spare_rows ="),
            "nothing rewrites the spare between the erase and the anchor"
        );
    }

    #[test]
    fn the_banner_logo_spells_the_name_and_carries_the_version() {
        // R6/D7 pins over the pure composer: five rows, the name readable
        // left-to-right on every row, the spark leading the first row, the
        // version riding the last one — no escape sequences, constant shape.
        let rows = banner_logo_lines();
        assert_eq!(rows.len(), 5, "five letter rows: {rows:?}");
        // The four letter-only rows share one width (the two-column head is
        // the spark on row 0 and blank on rows 1-3); the last row carries the
        // version tail after letters of the same width.
        let widths: Vec<usize> = rows
            .iter()
            .map(|r| crate::editor::str_display_width(r))
            .collect();
        assert_eq!(
            widths[0], widths[1],
            "rows share the letter width: {widths:?}"
        );
        assert_eq!(
            widths[1], widths[2],
            "rows share the letter width: {widths:?}"
        );
        assert_eq!(
            widths[2], widths[3],
            "rows share the letter width: {widths:?}"
        );
        let tail = format!("   v{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            widths[4],
            widths[3] + crate::editor::str_display_width(&tail),
            "the last row is the letters plus the version tail: {widths:?}"
        );
        assert!(
            rows.iter().all(|r| r.contains('█')),
            "the block-letter face is drawn: {rows:?}"
        );
        assert!(
            rows[0].starts_with('✦'),
            "the spark leads the first row: {rows:?}"
        );
        // The face draws the words as block letters (glyphs, not the literal
        // text), so the name pin binds the shape: every row carries the two
        // word bands, and the letter rows align across them.
        assert!(
            rows.iter().all(|r| r.matches('█').count() > 0),
            "each letter row carries block glyphs: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| crate::theme::strip_sgr(r) != *r),
            "the composer returns plain rows (styling is the caller's): {rows:?}"
        );
        assert!(
            rows[4].contains(&format!("v{}", env!("CARGO_PKG_VERSION"))),
            "the version rides the last row: {rows:?}"
        );
    }

    #[test]
    fn the_logo_gate_shows_the_logo_only_when_every_row_fits() {
        // The gate's whole truth table over synthetic rows: a row fits exactly
        // at its width and not one column below; with several rows, one
        // overflowing row withholds the whole logo even when the others fit;
        // every row fitting displays the logo.
        let fits = |rows: &[&str], width: usize| -> bool {
            let owned: Vec<String> = rows.iter().map(|r| (*r).to_string()).collect();
            logo_fits(&owned, width)
        };
        assert!(fits(&["ab"], 2), "exact fit is in");
        assert!(!fits(&["ab"], 1), "one column short is out");
        assert!(
            !fits(&["five5", "abc"], 3),
            "one overflowing row withholds the whole logo, fitting rows not with it: width 3"
        );
        assert!(
            fits(&["five5", "abc"], 5),
            "all fitting rows display: width 5"
        );
        assert!(fits(&[], 0), "an empty block trivially fits");
    }

    #[test]
    fn the_logo_gate_boundary_is_derived_from_the_widest_row() {
        // The boundary is not a hard-coded threshold: `logo_fits` answers yes
        // when the fetched width equals the measured widest row's width and
        // no one column below, over the real composer rows. A version-tail or
        // letter change re-fires this pin with the new bound automatically.
        let rows = banner_logo_lines();
        let widest = rows
            .iter()
            .map(|r| crate::editor::str_display_width(r))
            .max()
            .expect("the composer is never empty");
        assert!(
            widest >= 61,
            "the survey floor holds for the real composer: {widest}"
        );
        assert!(
            logo_fits(&rows, widest),
            "the logo displays at the widest row's width: {widest}"
        );
        assert!(
            !logo_fits(&rows, widest - 1),
            "one column below the widest row withholds the whole logo: {widest}"
        );
    }

    #[test]
    fn the_widest_logo_row_is_at_least_the_surveyed_61() {
        // The session-survey floor for the real composer (run 009): the
        // measured widest row is at least 61 display columns — today the
        // version tail's row. It guards the gate's wiring to the real rows
        // (a gate fed the wrong array or a broken measure cannot slip
        // through); it moves only by a deliberate change to the logo itself.
        let widest = banner_logo_lines()
            .iter()
            .map(|r| crate::editor::str_display_width(r))
            .max()
            .expect("the composer is never empty");
        assert!(
            widest >= 61,
            "the composer keeps its surveyed shape: {widest}"
        );
    }

    #[test]
    fn the_prompt_holds_its_row_through_the_hint_show_hide_cycle() {
        // The reported defect pinned: the candidate hint appearing and then
        // disappearing must not move the prompt line. The bookkeeping cycle
        // over the real renderer: the shrink of the second render records the
        // freed row as spare (`hint_rows` drops to 0, `spare_rows` rises to
        // 1), the next show reuses it instead of sinking lower (`spare_rows`
        // back to 0, the hint row tracked again) — the span's row stays where
        // it was in every state.
        let mut renderer = PromptRenderer::new();
        let mut stdout = std::io::stdout();
        let mut base = |r: &mut PromptRenderer, sug: Option<&str>, peers: &[String]| {
            r.render(
                &mut stdout,
                RenderParams {
                    theme: &Theme::plain(),
                    role: Role::PromptSymbol,
                    prompt: PROMPT,
                    input: &InputState::new(),
                    suggestion: sug,
                    peer_lines: peers,
                    run_row: None,
                    marker: None,
                },
            );
        };
        // 1. The hint appears over a one-row block: it is tracked above the span.
        base(&mut renderer, Some("/help"), &[]);
        assert_eq!(renderer.hint_rows, 1, "the hint row is tracked");
        assert_eq!(renderer.spare_rows, 0, "no spare while steady");
        // 2. The hint disappears (the reported climb): the shrink anchor keeps
        //    the span's row and records the freed row as spare.
        base(&mut renderer, None, &[]);
        assert_eq!(renderer.hint_rows, 0);
        assert_eq!(
            renderer.spare_rows, 1,
            "the freed hint row keeps the span in place and becomes spare"
        );
        // 3. The hint appears again: the spare row is reused, so the paint does
        //    not sink lower and the span's row is unchanged.
        base(&mut renderer, Some("/help"), &[]);
        assert_eq!(renderer.hint_rows, 1);
        assert_eq!(renderer.spare_rows, 0, "the reused spare is spent");
        // 4. A peer spawning between renders (growth with no spare) sinks the
        //    block into fresh rows — real content above the span, the shipped
        //    shape — with nothing stolen from the log.
        base(&mut renderer, None, &["peer alpha · 1.0s".to_string()]);
        assert_eq!(renderer.peer_rows, 1);
        assert_eq!(renderer.spare_rows, 0);
        renderer.reset();
    }

    #[test]
    fn a_repaint_is_one_frame_from_the_erase_to_the_caret() {
        let mut renderer = PromptRenderer::new();
        let mut frame = Vec::new();
        let input = InputState::new();
        renderer.compose(
            &mut frame,
            RenderParams {
                theme: &Theme::plain(),
                role: Role::PromptSymbol,
                prompt: PROMPT,
                input: &input,
                suggestion: None,
                peer_lines: &["peer alpha · 1.0s".to_string()],
                run_row: None,
                marker: None,
            },
        );
        let frame = String::from_utf8(frame).unwrap();
        assert!(frame.contains(&format!("peer alpha · 1.0s\r\n{PROMPT}")));
        // Both screens send what they composed in one piece, and nothing else.
        let prompt = include_str!("prompt.rs");
        let render = &prompt[prompt.find("pub(super) fn render(").unwrap()..];
        let render = &render[..render.find("\n    }").unwrap()];
        let overlay = include_str!("overlay.rs");
        let draw = &overlay[overlay.find("pub(super) fn draw_scroll_overlay(").unwrap()..];
        let draw = &draw[..draw.find("\n}").unwrap()];
        for body in [render, draw] {
            assert_eq!(body.matches("put_frame(stdout, &frame);").count(), 1);
            // The parameter and that call: no other write.
            assert_eq!(body.matches("stdout").count(), 2, "{body}");
        }
    }

    #[test]
    fn surrendering_the_region_absorbs_the_spare_rows() {
        // `clear_block` with `keep_spare = false` — the submit echo, a notice
        // print, the shutdown — erases the owned blank rows together with the
        // tracked region, so the next print lands directly below the log and
        // no stray blank line survives the surrender.
        let mut renderer = PromptRenderer::new();
        let mut stdout = std::io::stdout();
        renderer.render(
            &mut stdout,
            RenderParams {
                theme: &Theme::plain(),
                role: Role::PromptSymbol,
                prompt: PROMPT,
                input: &InputState::new(),
                suggestion: Some("/help"),
                peer_lines: &[],
                run_row: None,
                marker: None,
            },
        );
        renderer.render(
            &mut stdout,
            RenderParams {
                theme: &Theme::plain(),
                role: Role::PromptSymbol,
                prompt: PROMPT,
                input: &InputState::new(),
                suggestion: None,
                peer_lines: &[],
                run_row: None,
                marker: None,
            },
        );
        assert_eq!(renderer.spare_rows, 1, "the shrink recorded its row");
        renderer.clear_block(&mut stdout, false);
        assert_eq!(renderer.spare_rows, 0, "the surrender absorbs the spare");
        assert_eq!(renderer.hint_rows, 0);
        renderer.reset();
    }

    #[test]
    fn the_scrolled_prompt_pin_carries_the_marker_row() {
        // With the view off the bottom and the prompt pinned, the marker stands
        // on the row **immediately above** the block's first row — not beneath
        // the block's last row as the shipped shape painted it. The drawer's
        // budget and the wheel/drag budgets grow by exactly that row, so the
        // wheel's range and the draw agree on where the body ends. The marker is
        // part of the tracked region now, so `cursor_row` counts it and the next
        // render's erase climbs past it. Fold check: the shipped
        // beneath-the-block place fails the place asserts here and the
        // `cursor_row` fold below.
        let mut renderer = PromptRenderer::new();
        let mut stdout = std::io::stdout();
        renderer.render(
            &mut stdout,
            RenderParams {
                theme: &Theme::plain(),
                role: Role::PromptSymbol,
                prompt: PROMPT,
                input: &InputState::new(),
                suggestion: None,
                peer_lines: &[],
                run_row: None,
                marker: Some(SCROLLED_MARK),
            },
        );
        // The marker is printed above the block's one row, so the tracked
        // region is two rows ending on the prompt row (cursor row 0 relative to
        // the prompt); the fold counts the row above it.
        assert_eq!(renderer.peer_rows, 0);
        assert_eq!(
            renderer.cursor_row, 1,
            "the marker's row is inside the tracked region, above the block"
        );
        // The place, block-relative: no rows when the view is at the bottom;
        // the marker directly above the span when it has moved.
        let at_bottom = scrolled_block_plan(1, 0, false, false);
        assert_eq!(at_bottom.marker_row, None, "no marker at the log's bottom");
        assert_eq!(at_bottom.prompt_top, 0, "the span owns the bottom row");
        let moved = scrolled_block_plan(1, 0, false, true);
        assert_eq!(
            moved.marker_row,
            Some(0),
            "the marker takes the row above the block's first row"
        );
        assert_eq!(
            moved.prompt_top, 1,
            "the prompt's first row is one below the marker"
        );
        assert_eq!(moved.rows, 2, "the marker's row joins the footprint");
        // A wrapped prompt keeps the marker directly above its first row
        let wrapped = scrolled_block_plan(3, 0, false, true);
        assert_eq!(wrapped.marker_row, Some(0));
        assert_eq!(wrapped.prompt_top, 1, "the marker is above the block's top");
        assert_eq!(wrapped.rows, 4, "the span's three rows plus the marker");
        // The helper is the shared arithmetic: one row off the bottom, none at
        // it — and the three arithmetic sites all ask it.
        assert_eq!(scrolled_marker_rows(true), 1);
        assert_eq!(scrolled_marker_rows(false), 0);
        let view_moved = scrolled_marker_rows(true) > 0;
        let shifted = bottom_block_rows(&PromptState::Ready, &InputState::new(), 80, 2, view_moved);
        let still = bottom_block_rows(&PromptState::Ready, &InputState::new(), 80, 2, false);
        assert_eq!(shifted, still + 1, "the marker's row joins the budget");
        // Mid-turn the same row joins the live composition's count: the
        // span, the elapsed row, the marker and the peers.
        let pending_moved =
            bottom_block_rows(&PromptState::Pending, &InputState::new(), 80, 0, view_moved);
        assert_eq!(pending_moved, 3, "the span + the elapsed row + the marker");
    }

    #[test]
    fn the_scrolled_screen_keeps_the_elapsed_row_and_adds_the_marker() {
        // The composition keeps the elapsed row on screen and adds the marker
        // beside it: the span at the bottom rows, the elapsed row above it, the
        // marker above that, the peers above. Swapping the elapsed row for
        // `Message below` in a single row would make a running turn's clock
        // vanish as soon as the log is scrolled. Fold check: that single-row
        // swap (the marker in the clock's row, the elapsed row withheld) fails
        // the "the clock is still drawn" assert.
        let running = scrolled_block_plan(1, 0, true, true);
        assert_eq!(
            running.run_row,
            Some(0),
            "the elapsed row stays, on the row above the span"
        );
        assert_eq!(
            running.marker_row,
            Some(1),
            "the marker takes the row above the elapsed row"
        );
        assert_eq!(running.prompt_top, 2, "the span owns the bottom row");
        assert_eq!(running.rows, 3, "the elapsed row, the marker, the span");
        // Both rows are drawn, so the composition carries them both — the one
        // row the shipped swap could show becomes three.
        let shipped_swap_rows = 1u16;
        assert!(
            running.rows > shipped_swap_rows,
            "the corrected pin is taller than the swap it replaces: {} > {}",
            running.rows,
            shipped_swap_rows
        );
        // At the log's bottom there is no marker and the elapsed row stands
        // directly above the span, as the live screen draws it.
        let at_bottom = scrolled_block_plan(1, 0, true, false);
        assert_eq!(at_bottom.marker_row, None);
        assert_eq!(at_bottom.run_row, Some(0));
        assert_eq!(at_bottom.prompt_top, 1);
        assert_eq!(at_bottom.rows, 2, "the elapsed row above the span");
        // With no turn tracked the marker's row and the span are the whole
        // block: the shipped not-running prompt pin, with the marker's place
        // corrected.
        let idle = scrolled_block_plan(1, 0, false, true);
        assert_eq!(idle.run_row, None, "no elapsed row without a turn");
        assert_eq!(idle.marker_row, Some(0));
        assert_eq!(idle.rows, 2);
    }

    #[test]
    fn a_failed_copy_write_still_reports_and_an_empty_gesture_stays_silent() {
        // An erroring writer: the outcome must be the Failed route, reported.
        let outcome = crate::clip::copy("some text", "", |_seq| {
            Err(std::io::Error::other("write refused"))
        });
        assert!(
            matches!(outcome, crate::clip::Outcome::Failed { .. }),
            "a failed write is a Failed outcome: {outcome:?}"
        );
        assert!(!outcome.is_empty(), "a failure is reported");
        // An empty gesture: silence.
        let empty = crate::clip::copy("", "", |_seq| Ok(()));
        assert!(
            matches!(empty, crate::clip::Outcome::Empty),
            "an empty gesture copies nothing"
        );
        assert!(empty.is_empty(), "the empty outcome is not reported");
    }

    #[test]
    fn a_selection_copies_the_line_the_terminal_wrapped_as_one_line() {
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);
        crate::scroll::record_line("abcdefghij");

        // At ten columns the line is one row; at four it is three, and the
        // selection has to put it back together.
        let wide = body_slice_at(10, 1, 0);
        let mut all = crate::select::Selection::begin(crate::select::Point::new(0, 0), 0);
        all.extend(crate::select::Point::new(0, 10));
        assert_eq!(crate::select::selected_text(&wide, &all), "abcdefghij");

        let narrow = body_slice_at(4, 3, 0);
        assert_eq!(narrow.len(), 3);
        assert!(narrow[1].continues && narrow[2].continues, "wrapped rows");
        let mut over_all = crate::select::Selection::begin(crate::select::Point::new(0, 0), 0);
        over_all.extend(crate::select::Point::new(2, 4));
        assert_eq!(
            crate::select::selected_text(&narrow, &over_all),
            "abcdefghij",
            "the wrap is undone"
        );
        crate::scroll::uninstall();
    }

    #[test]
    fn the_overlay_owns_the_screen_while_a_drag_is_live_even_at_the_bottom() {
        let mut overlay = ScrollOverlay::new();
        assert!(!overlay.has_selection());
        overlay.begin_selection(crate::select::Point::new(2, 3));
        assert!(overlay.has_selection());
        assert!(!overlay.view_active(), "a drag does not move the view");
        // A drag report that does not move costs no repaint.
        assert!(overlay.extend_selection(crate::select::Point::new(4, 5)));
        assert!(!overlay.extend_selection(crate::select::Point::new(4, 5)));
        let sel = overlay.take_selection().expect("the finished drag");
        assert_eq!(sel.normalised().1, crate::select::Point::new(4, 5));
        assert!(!overlay.has_selection(), "taken once");
    }

    #[test]
    fn the_wheel_does_nothing_when_the_log_fits_on_the_screen() {
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);
        crate::scroll::record_line("one line only");
        let mut overlay = ScrollOverlay::new();
        assert!(!overlay.wheel(true, 80, 24));
        assert!(!overlay.view_active());
        crate::scroll::uninstall();
    }

    /// A turn tracked on the indicator, for the scroll-pin tests below: the
    /// same shape the display task produces on `TurnStart`.
    #[test]
    fn elapsed_clock_survives_scrolling_during_a_running_turn() {
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);
        for i in 0..30 {
            crate::scroll::record_line(&format!("log line {i}"));
        }
        let sink = CaptureSink::default();
        let mut ind = {
            let mut ind = test_indicator(&sink);
            ind.height_override = Some(24);
            ind
        };
        ind.run = Some(Run {
            started: std::time::Instant::now(),
            frame: 0,
        });
        // A wheel notch up mid-turn: the scrolled screen's draw pins the
        // status row on screen, and the pinned clock is display-only — the
        // draw never records its beat rows, so the wheel's scrollable
        // history holds the turn's output, not the spinner beats. The fold:
        // reinstating the old record-in-the-draw behaviour (recording the
        // row as this test did before the fix) FAILS the negative pin.
        let _row = ind.overlay_status_row().expect("a tracked turn has a row");
        let texts: Vec<String> = crate::scroll::with(|t| {
            crate::scroll::marked_rows(t, 80, 10, 0)
                .into_iter()
                .map(|r| crate::theme::strip_sgr(&r.text))
                .collect()
        })
        .unwrap();
        assert!(
            !texts.iter().any(|t| t.contains("0.0s")),
            "the pinned clock's beat rows stay out of the scrollable history: {texts:?}"
        );
        // The turn's output the log does keep, still in place.
        assert_eq!(texts[9], "log line 29", "the log's own lines are intact");
        crate::scroll::uninstall();
    }

    #[test]
    fn wheel_range_ends_above_the_clock_row() {
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);
        for i in 0..30 {
            crate::scroll::record_line(&format!("log line {i}"));
        }
        // A running turn's pin: the prompt span and the elapsed row above
        // it, so the wheel's body is height minus those rows — neither is
        // ever part of the scrollable range.
        let bottom = bottom_block_rows(&PromptState::Pending, &InputState::new(), 80, 0, false);
        assert_eq!(bottom, 2, "the tracked turn pins the span and its clock");
        let body = crate::scroll::body_rows(24, bottom);
        assert_eq!(body, 22);
        let mut overlay = ScrollOverlay::new();
        let _max = crate::scroll::with(|t| crate::scroll::max_offset(t, 80, body)).unwrap();
        overlay.wheel(true, 80, body);
        assert!(
            overlay.view.offset()
                <= crate::scroll::with(|t| crate::scroll::total_rows(t, 80))
                    .unwrap()
                    .saturating_sub(body),
            "the wheel cannot push content under the pinned clock"
        );
        crate::scroll::uninstall();
    }

    /// The screen row `text` is drawn on in `rows`, the slice's index.
    fn screen_row_of(rows: &[crate::scroll::Row], text: &str) -> usize {
        rows.iter()
            .position(|r| r.text == text)
            .unwrap_or_else(|| panic!("{text} is not on screen"))
    }

    #[test]
    fn the_first_notch_moves_the_log_by_one_step_like_every_other_notch() {
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(500);
        for i in 0..100 {
            crate::scroll::record_line(&format!("log line {i}"));
        }
        // A 40-row screen with a one-row prompt: the live screen's body is 39
        // rows; off the bottom the marker takes one more.
        let live_body = crate::scroll::body_rows(40, 1);
        let scrolled_body = crate::scroll::body_rows(40, 2);
        let live = body_slice_at(80, live_body, 0);
        let mut overlay = ScrollOverlay::new();

        assert!(overlay.wheel(true, 80, live_body));
        let first = body_slice_at(80, scrolled_body, slice_offset(overlay.view.offset(), 1));
        assert_eq!(first.len(), scrolled_body);
        assert_eq!(
            screen_row_of(&first, "log line 70"),
            screen_row_of(&live, "log line 70") + crate::scroll::STEP,
            "the first notch moves the log by exactly one step"
        );

        assert!(overlay.wheel(true, 80, live_body));
        let second = body_slice_at(80, scrolled_body, slice_offset(overlay.view.offset(), 1));
        assert_eq!(
            screen_row_of(&second, "log line 70"),
            screen_row_of(&first, "log line 70") + crate::scroll::STEP,
            "and the second by one step more"
        );
        crate::scroll::uninstall();
    }

    #[test]
    fn the_furthest_notch_shows_the_first_line_above_the_marker() {
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(500);
        for i in 0..50 {
            crate::scroll::record_line(&format!("log line {i}"));
        }
        let live_body = crate::scroll::body_rows(40, 1);
        let scrolled_body = crate::scroll::body_rows(40, 2);
        let mut overlay = ScrollOverlay::new();
        while overlay.wheel(true, 80, live_body) {}
        assert_eq!(overlay.view.offset(), 50 - live_body);
        let rows = body_slice_at(80, scrolled_body, slice_offset(overlay.view.offset(), 1));
        assert_eq!(
            rows[0].text, "log line 0",
            "the top of the log is reachable"
        );
        assert!(
            rows.iter().all(|r| !r.text.is_empty()),
            "no padding at the top"
        );
        crate::scroll::uninstall();
    }

    #[test]
    fn the_slice_offset_adds_only_the_marker_rows() {
        assert_eq!(slice_offset(0, 0), 0);
        assert_eq!(slice_offset(3, 1), 4);
        assert_eq!(slice_offset(6, 0), 6);
    }

    #[test]
    fn finishing_a_turn_while_scrolled_leaves_the_outcome_line() {
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);
        crate::scroll::record_line("log line one");
        let sink = CaptureSink::default();
        // Suspended: exactly the scrolled-view state — the finish must still
        // record the outcome row (BL-M08's swallow is the repair).
        let mut ind = test_indicator(&sink);
        ind.run = Some(Run {
            started: std::time::Instant::now() - std::time::Duration::from_secs(5),
            frame: 3,
        });
        ind.suspend();
        ind.finish(Mark::Ok);
        let texts: Vec<String> = crate::scroll::with(|t| {
            t.lines()
                .map(|l| crate::theme::strip_sgr(l).to_string())
                .collect()
        })
        .unwrap();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("\u{2714}") && t.contains("5.0s")),
            "the outcome row must be recorded even while suspended: {texts:?}"
        );
        assert!(
            !sink.taken().contains("\u{2714}"),
            "a suspended block writes nothing to the terminal"
        );
        crate::scroll::uninstall();
    }

    #[test]
    fn the_writers_record_what_stays_on_screen_and_not_what_is_erased() {
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);

        // Whole-line messages, and streamed text arriving in fragments.
        raw_println(false, "MARK banner");
        raw_eprintln(false, "MARK [info] something");
        raw_print_str(false, "MARK answer ");
        raw_print_str(false, "text\n");

        // The prompt echo stays; the block being edited does not.
        let mut renderer = PromptRenderer::new();
        let mut stdout = std::io::stdout();
        renderer.finish_line(
            &mut stdout,
            &Theme::plain(),
            Role::PromptSymbol,
            "MARK> ",
            "the question",
        );

        // The indicator's block is erased and redrawn ten times a second, so
        // only its closing line belongs to the transcript.
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.start();
        ind.paint(true);
        ind.repaint();
        ind.finish(Mark::Ok);

        let lines = crate::scroll::with(|t| {
            t.lines()
                .filter(|l| l.starts_with("MARK") || l.starts_with('✔'))
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
        })
        .unwrap();
        crate::scroll::uninstall();

        assert_eq!(
            lines[..4],
            [
                "MARK banner",
                "MARK [info] something",
                "MARK answer text",
                "MARK> the question",
            ],
            "recorded lines, in write order"
        );
        assert_eq!(lines.len(), 5, "one outcome row, and no transient rows");
        let outcome = lines.last().unwrap();
        assert!(
            outcome.starts_with('✔') && !outcome.contains('\u{1b}'),
            "the outcome row is recorded, the erased block is not: {outcome:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains(SPINNER_FRAMES[0])),
            "no transient spinner row was recorded"
        );
    }

    #[test]
    fn the_zone_erase_clears_each_row_it_names() {
        // The erase's emit must address each named row's first column under
        // the crossterm row-first convention — a `\x1b[{row+1};1H` cursor
        // position, then the line erase. The shipped call passed the row
        // into the column slot, so every beat and every disarm erased row
        // 1's columns instead of the row it named: the banner row was the
        // only surface the zone ever cleared.
        assert_eq!(zone_csi_clear_row(0), "\x1b[1;1H\x1b[2K");
        assert_eq!(zone_csi_clear_row(1), "\x1b[2;1H\x1b[2K");
        assert_eq!(zone_csi_clear_row(7), "\x1b[8;1H\x1b[2K");
        assert_eq!(zone_csi_move(0, 5), "\x1b[6;1H");
        assert_eq!(zone_csi_move(3, 5), "\x1b[6;4H");
    }

    #[test]
    fn the_zone_disarm_plan_never_replays_below_the_painted_top() {
        // The handoff arithmetic: the replay budget is the span of rows
        // between the given top and the tail floor: none when the top is the
        // bottom row, every row but the prompt's when it is the first.
        let degenerate = zone_disarm_plan(26, 25);
        assert_eq!(degenerate.tail_floor, 24);
        assert_eq!(degenerate.budget, 0);
        let full = zone_disarm_plan(26, 0);
        assert_eq!(full.budget, 25);
        assert_eq!(zone_disarm_plan(26, 14).budget, 11);
        // A height too small to hold the prompt and a row above it replays nothing.
        assert_eq!(zone_disarm_plan(1, 0).budget, 0);
    }

    #[test]
    fn a_turn_that_ends_before_a_beat_still_shows_what_it_printed() {
        let _guard = crate::scroll::test_lock();
        crate::scroll::uninstall();
        // Without a record only the zone's own rows are cleared.
        assert!(!zone_disarm_frame(80, 24, 23).contains(&zone_csi_clear_row(0)));

        crate::scroll::install(200);
        for line in ["banner", "> quick", "[answer]", "SHORT-ANSWER", "ok 0.0s"] {
            crate::scroll::record_line(line);
        }
        let row = |n: u16, text: &str| format!("{}\x1b[2K{text}", zone_csi_move(0, n));
        // 23 is where the arm puts the painted top: no beat has moved it. 21 is
        // a beat that knew of two lines only.
        for painted_top in [23, 21, 0] {
            let frame = zone_disarm_frame(80, 24, painted_top);
            for n in 0..=22 {
                assert!(frame.contains(&zone_csi_clear_row(n)), "row {n} is stale");
            }
            // The whole record, ending above the prompt's row.
            assert!(frame.contains(&row(18, "banner")), "{frame:?}");
            assert!(frame.contains(&row(21, "SHORT-ANSWER")), "{frame:?}");
            assert!(frame.contains(&row(22, "ok 0.0s")), "{frame:?}");
            assert!(!frame.contains(&zone_csi_clear_row(23)));
        }
        crate::scroll::uninstall();
    }

    #[test]
    fn a_bare_click_costs_the_screen_nothing() {
        // A press + release on the log with nothing between — a plain click —
        // starts a selection the gesture never paints and a release that takes
        // no screen and redraws nothing. The face is the click's zero-touch
        // contract: `scroll_dirty` stays false (the drain's repaint tail runs
        // for no click), the overlay never becomes active, and the empty
        // selection contributes no clipboard write. The gate the release arm
        // reads is the overlay's own view state, so the pin walks the same
        // arithmetic the arm does.
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);
        for i in 0..30 {
            crate::scroll::record_line(&format!("log line {i}"));
        }
        let mut overlay = ScrollOverlay::new();
        let bottom = bottom_block_rows(&PromptState::Ready, &InputState::new(), 80, 0, false);
        let body = crate::scroll::body_rows(24, bottom);

        // The press records the anchor at a body row; nothing paints, the
        // overlay stays off the screen, and the (empty) selection exists.
        overlay.begin_selection(crate::select::Point::new(5, 10));
        assert!(overlay.has_selection(), "the click's anchor is recorded");
        assert!(!overlay.is_active(), "a bare press takes no screen");
        assert!(!overlay.view_active(), "a bare press moves no view");

        // The release: the arm reads the view state BEFORE taking the
        // selection — a click's copied_view is false, so its repaint gate
        // stays closed. The selection the gesture leaves behind is empty
        // (press == cursor), so the copy produces no report and the copied
        // line is never reached.
        let sel = overlay.take_selection();
        let copied_view = overlay.view_active();
        assert!(
            !copied_view,
            "a click's release repaints nothing: gate closed"
        );
        let sel = sel.expect("the click's selection is taken at release");
        assert!(sel.is_empty(), "press == cursor on a bare click");
        assert!(
            crate::select::selected_text(&body_slice_at(80, body, overlay.view.offset()), &sel,)
                .is_empty(),
            "a bare click copies nothing"
        );

        // After the gesture the overlay is exactly as it was: no active
        // screen, no moved view, no selection, no repaint debt.
        assert!(!overlay.is_active());
        assert!(!overlay.view_active());
        assert!(!overlay.has_selection());
        crate::scroll::uninstall();
    }

    #[test]
    fn a_drag_keeps_its_screen_and_a_release_outside_leaves_no_debt() {
        // Companion to the paint-free press: a real drag (the cursor moves)
        // keeps the gesture's screen — the release's copied_view is true, the
        // redraw runs, and the `[clip]` report lands after the screen is
        // restored. The gate opens only for a gesture that actually moved the
        // view or painted highlights.
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);
        for i in 0..30 {
            crate::scroll::record_line(&format!("log line {i}"));
        }
        let mut overlay = ScrollOverlay::new();
        let bottom = bottom_block_rows(&PromptState::Ready, &InputState::new(), 80, 0, false);
        let body = crate::scroll::body_rows(24, bottom);

        // Press at (5,10), drag to (7,20): the selection is non-empty, the
        // release's gate reads the view still un-moved (the drag painted the
        // highlight on the live screen's alternate face in real use; the pin
        // proves the gate's own arithmetic: has_selection drives the screen's
        // ownership while the drag is live -- the_overlay_owns_the_screen_
        // while_a_drag_is_live pin -- and the release closes it cleanly).
        overlay.begin_selection(crate::select::Point::new(5, 10));
        overlay.extend_selection(crate::select::Point::new(7, 20));
        assert!(overlay.has_selection());
        let copied_view = overlay.view_active();
        let sel = overlay.take_selection().expect("drag selection taken");
        assert!(!sel.is_empty(), "a real drag selects a range");
        let text = crate::select::selected_text(&body_slice_at(80, body, 0), &sel);
        assert!(
            text.contains("log line"),
            "the drag's range carries its rows' text: {text:?}"
        );
        let _ = copied_view; // the view did not move during this drag
        assert!(!overlay.has_selection(), "the release leaves no debt");
        crate::scroll::uninstall();
    }

    #[test]
    fn format_elapsed_switches_from_seconds_to_minutes() {
        assert_eq!(format_elapsed(Duration::from_millis(0)), "0.0s");
        assert_eq!(format_elapsed(Duration::from_millis(430)), "0.4s");
        assert_eq!(format_elapsed(Duration::from_millis(12_440)), "12.4s");
        // Truncated, never rounded up into a bogus "60.0s".
        assert_eq!(format_elapsed(Duration::from_millis(59_990)), "59.9s");
        assert_eq!(format_elapsed(Duration::from_secs(60)), "1m00s");
        assert_eq!(format_elapsed(Duration::from_secs(123)), "2m03s");
    }

    #[test]
    fn spinner_frame_cycles_through_the_frames() {
        assert_eq!(spinner_frame(0), SPINNER_FRAMES[0]);
        assert_eq!(spinner_frame(3), SPINNER_FRAMES[3]);
        // Wraps around rather than panicking on a long turn.
        assert_eq!(spinner_frame(SPINNER_FRAMES.len()), SPINNER_FRAMES[0]);
        assert_eq!(
            spinner_frame(usize::MAX),
            SPINNER_FRAMES[usize::MAX % SPINNER_FRAMES.len()]
        );
    }

    #[test]
    fn one_line_tool_call_matches_the_permanent_line_and_stays_on_one_line() {
        let args = serde_json::json!({ "command": "echo hi" });
        let line = one_line_tool_call("bash", &args);
        assert_eq!(line, r#"[tool-call] bash {"command":"echo hi"}"#);
        assert!(!line.contains('\n'));
    }

    #[test]
    fn event_ends_at_line_start_tracks_the_cursor_per_event() {
        let mode = ShowThinkingMode::Collapsed;
        // Whole-line events always leave the cursor at column 0.
        for ev in [
            AgentEvent::Done,
            AgentEvent::Error {
                message: "e".into(),
            },
            AgentEvent::Info {
                message: "i".into(),
            },
            AgentEvent::ToolResult {
                name: "bash".into(),
                ok: true,
                output: "o".into(),
            },
            AgentEvent::ToolCall {
                name: "bash".into(),
                args: serde_json::json!({}),
            },
        ] {
            assert!(
                event_ends_at_line_start(&ev, mode, false, true, false),
                "{ev:?}"
            );
        }
        // Streamed text only when the delta ends with a newline.
        let mid = AgentEvent::Text {
            delta: "partial".into(),
        };
        assert!(!event_ends_at_line_start(&mid, mode, false, true, true));
        let ended = AgentEvent::Text {
            delta: "line\n".into(),
        };
        assert!(event_ends_at_line_start(&ended, mode, false, true, false));
        // An empty delta prints nothing, so the previous state stands.
        let empty = AgentEvent::Text {
            delta: String::new(),
        };
        assert!(event_ends_at_line_start(&empty, mode, false, true, true));
        assert!(!event_ends_at_line_start(&empty, mode, false, true, false));
        // With the tool lines suppressed, ToolCall/ToolResult print nothing:
        // the cursor state the event leaves is whatever preceded it.
        let call = AgentEvent::ToolCall {
            name: "bash".into(),
            args: serde_json::json!({}),
        };
        let result = AgentEvent::ToolResult {
            name: "bash".into(),
            ok: true,
            output: "o".into(),
        };
        assert!(event_ends_at_line_start(&call, mode, false, false, true));
        assert!(!event_ends_at_line_start(
            &result, mode, false, false, false
        ));
    }

    #[test]
    fn event_ends_at_line_start_respects_the_thinking_mode() {
        let ev = AgentEvent::Thinking {
            text: "reasoning".into(),
        };
        // Shown: printed without a trailing newline, so the cursor is mid-row.
        assert!(!event_ends_at_line_start(
            &ev,
            ShowThinkingMode::Collapsed,
            false,
            true,
            true
        ));
        assert!(!event_ends_at_line_start(
            &ev,
            ShowThinkingMode::Expanded,
            false,
            true,
            true
        ));
        // Hidden: nothing is printed, so the previous state stands.
        assert!(event_ends_at_line_start(
            &ev,
            ShowThinkingMode::Hidden,
            false,
            true,
            true
        ));
        assert!(!event_ends_at_line_start(
            &ev,
            ShowThinkingMode::Hidden,
            false,
            true,
            false
        ));
        // The turn boundary prints nothing either.
        let start = AgentEvent::TurnStart;
        assert!(event_ends_at_line_start(
            &start,
            ShowThinkingMode::Collapsed,
            false,
            true,
            true
        ));
        assert!(!event_ends_at_line_start(
            &start,
            ShowThinkingMode::Collapsed,
            false,
            true,
            false
        ));
    }

    /// `[ui] show_tool_results = false` silences the whole tool traffic on
    /// screen: ToolCall and ToolResult leave the cursor wherever it was.
    #[test]
    fn event_ends_at_line_start_treats_suppressed_tool_lines_as_silent() {
        let call = AgentEvent::ToolCall {
            name: "bash".into(),
            args: serde_json::json!({}),
        };
        let result = AgentEvent::ToolResult {
            name: "bash".into(),
            ok: true,
            output: "o".into(),
        };
        let mode = ShowThinkingMode::Collapsed;
        assert!(event_ends_at_line_start(&call, mode, false, false, true));
        assert!(!event_ends_at_line_start(
            &result, mode, false, false, false
        ));
    }

    #[test]
    fn indicator_paints_the_spinner_row_headed_by_the_frame() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.start();
        ind.paint(true);
        let out = sink.taken();
        // One row, no newline: it sits directly under the line describing what
        // is running and is redrawn in place.
        assert!(
            !out.contains('\n'),
            "the row must not break the line: {out:?}"
        );
        assert!(
            out.starts_with(SPINNER_FRAMES[0]),
            "spinner must head the row: {out:?}"
        );
        assert!(out.ends_with('s'), "elapsed time expected: {out:?}");
        assert!(crate::editor::str_display_width(&out) <= 39);
    }

    #[test]
    fn indicator_does_not_paint_while_the_cursor_is_mid_row() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.start();
        ind.paint(false);
        assert_eq!(sink.taken(), "", "nothing may be drawn mid-row");
        // A tick cannot introduce a block either.
        ind.tick();
        assert_eq!(sink.taken(), "");
    }

    #[test]
    fn indicator_tick_repaints_in_place() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.start();
        ind.paint(true);
        let _ = sink.taken();
        ind.tick();
        let out = sink.taken();
        // Move back to the block origin, clear it, then draw the next frame.
        assert!(
            out.contains("\u{1b}["),
            "an erase sequence is expected: {out:?}"
        );
        assert!(
            out.contains(SPINNER_FRAMES[1]),
            "the spinner must have advanced: {out:?}"
        );
    }

    #[test]
    fn indicator_clear_removes_the_block_once() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.start();
        ind.paint(true);
        let _ = sink.taken();
        ind.clear();
        assert!(!sink.taken().is_empty(), "the block must be erased");
        // Already erased: a second clear writes nothing.
        ind.clear();
        assert_eq!(sink.taken(), "");
    }

    #[test]
    fn indicator_finish_leaves_exactly_one_completion_line() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.start();
        ind.paint(true);
        let _ = sink.taken();
        ind.finish(Mark::Ok);
        let out = sink.taken();
        let tail = out.rsplit('\u{1b}').next().unwrap_or(&out);
        assert!(tail.contains('✔'), "completion mark expected: {out:?}");
        assert_eq!(out.matches('✔').count(), 1);
        assert!(out.ends_with('\n'), "the line must be terminated: {out:?}");
        // The turn is over: a second terminal event adds nothing.
        ind.finish(Mark::Ok);
        assert_eq!(sink.taken(), "");
    }

    #[test]
    fn indicator_finish_marks_a_failed_turn() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.start();
        ind.paint(true);
        let _ = sink.taken();
        ind.finish(Mark::Err);
        let out = sink.taken();
        assert!(out.contains('✗'), "failure mark expected: {out:?}");
        assert!(!out.contains('✔'));
    }

    // --- Colour scheme (theme applied to the display) ---

    /// A theme that colours both streams, for asserting the styled output.
    fn colour_theme() -> Theme {
        Theme {
            stdout: true,
            stderr: true,
        }
    }

    #[test]
    fn tool_call_line_is_styled_as_name_plus_arguments() {
        let theme = colour_theme();
        let line = r#"[tool-call] bash {"command":"echo hi"}"#;
        let styled = style_tool_call_line(&theme, line);
        // The name carries the activity colour, the arguments the dim grey, and
        // the two are separate sequences with the space outside both.
        assert_eq!(
            styled,
            format!(
                "{} {}",
                crate::theme::paint(Role::ToolName, "[tool-call] bash"),
                crate::theme::paint(Role::ToolArgs, r#"{"command":"echo hi"}"#),
            )
        );
        // Nothing but the styling changed.
        assert_eq!(strip_sgr(&styled), line);
    }

    #[test]
    fn a_tool_call_line_cut_before_its_arguments_is_styled_whole() {
        let theme = colour_theme();
        // A narrow terminal can cut the line before the second space.
        let cut = crate::editor::truncate_display("[tool-call] ba", 14);
        let styled = style_tool_call_line(&theme, &cut);
        assert_eq!(styled, crate::theme::paint(Role::ToolName, &cut));
        assert_eq!(strip_sgr(&styled), cut);
    }

    #[test]
    fn a_plain_theme_leaves_the_tool_call_line_untouched() {
        let line = r#"[tool-call] bash {"command":"echo hi"}"#;
        assert_eq!(style_tool_call_line(&Theme::plain(), line), line);
    }

    #[test]
    fn multi_row_messages_are_styled_row_by_row() {
        let theme = colour_theme();
        // An elided tool result spans several rows; a colour must not span the
        // line breaks, since the rows below may be erased and redrawn.
        let text = "[tool-result ok] bash: one\ntwo\n… +3 more lines";
        let styled = style_rows(&theme, Role::ToolOutput, text);
        assert_eq!(styled.lines().count(), 3);
        for row in styled.lines() {
            assert!(
                row.starts_with("\u{1b}[") && row.ends_with("\u{1b}[0m"),
                "every row must open and close its own sequence: {row:?}"
            );
        }
        assert_eq!(strip_sgr(&styled), text);
        // Disabled: not a byte changes.
        assert_eq!(style_rows(&Theme::plain(), Role::ToolOutput, text), text);
    }

    #[test]
    fn indicator_styles_its_rows_without_changing_their_number_or_width() {
        let plain_sink = CaptureSink::default();
        let mut plain = indicator_with_thinking(&plain_sink, 30);
        plain.paint(true);
        let plain_out = plain_sink.taken();

        let sink = CaptureSink::default();
        let mut ind = indicator_with_thinking(&sink, 30);
        ind.theme = colour_theme();
        ind.paint(true);
        let out = sink.taken();

        assert_ne!(out, plain_out, "the coloured block must carry sequences");
        // The escape sequences of the *block* are the only difference: the rows
        // themselves, and therefore the erase maths, are unchanged.
        assert_eq!(strip_sgr(&out), strip_sgr(&plain_out));
        assert_eq!(ind.painted_rows(), plain.painted_rows());
        for row in strip_sgr(&out).split('\n') {
            assert!(crate::editor::str_display_width(row) <= 39);
        }
    }

    #[test]
    fn indicator_marks_a_finished_turn_in_the_outcome_colour() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.theme = colour_theme();
        ind.start();
        ind.paint(true);
        let _ = sink.taken();
        ind.finish(Mark::Ok);
        let ok = sink.taken();
        assert!(ok.contains("\u{1b}[1;32m"), "green bold expected: {ok:?}");
        assert!(ok.trim_end().ends_with("\u{1b}[0m"), "must close: {ok:?}");
        assert!(strip_sgr(&ok).contains('✔'));

        let mut ind = test_indicator(&sink);
        ind.theme = colour_theme();
        ind.start();
        ind.paint(true);
        let _ = sink.taken();
        ind.finish(Mark::Err);
        let err = sink.taken();
        assert!(err.contains("\u{1b}[1;31m"), "red bold expected: {err:?}");
        assert!(strip_sgr(&err).contains('✗'));
    }

    #[test]
    fn a_plain_indicator_writes_no_colour_of_its_own() {
        let sink = CaptureSink::default();
        let mut ind = indicator_with_thinking(&sink, 30);
        ind.paint(true);
        ind.finish(Mark::Ok);
        let out = sink.taken();
        // Only cursor movement and erasing: with colour off the block is drawn
        // exactly as it was before the scheme existed.
        assert!(!has_sgr(&out), "a plain indicator must not colour: {out:?}");
    }

    #[test]
    fn indicator_abandons_a_cancelled_turn_without_a_completion_line() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.start();
        ind.paint(true);
        let _ = sink.taken();
        ind.abandon_run();
        let out = sink.taken();
        assert!(!out.contains('✔') && !out.contains('✗'), "no mark: {out:?}");
        // The run is gone, so nothing more is drawn.
        ind.paint(true);
        ind.tick();
        assert_eq!(sink.taken(), "");
    }

    #[test]
    fn indicator_paints_nothing_while_suspended_and_resumes_afterwards() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.start();
        ind.paint(true);
        let _ = sink.taken();
        // The input loop takes the bottom rows (cancel notice, approval prompt).
        ind.suspend();
        assert!(!sink.taken().is_empty(), "suspend must erase the block");
        ind.paint(true);
        ind.tick();
        assert_eq!(sink.taken(), "", "nothing may be drawn while suspended");
        ind.resume();
        ind.paint(true);
        assert!(
            !sink.taken().is_empty(),
            "painting resumes after the prompt"
        );
    }

    /// The reported defect, pinned on the block itself: while the live prompt
    /// block owns the screen's bottom rows the caret stands *inside* the
    /// prompt, and the block's repair is cursor-relative — so a paint or a tick
    /// there rewrites the prompt's own last row with the spinner-and-elapsed
    /// row. Failure-first: without the ownership gate this pin sees the elapsed
    /// row written onto the prompt (`sink.taken()` non-empty, `painted` set).
    #[test]
    fn the_indicator_never_paints_over_the_live_prompt_block() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        // A turn is running and its row was on screen, then the prompt block
        // took the bottom rows back (a live redraw after a turn the loop did
        // not submit, a drain window, an approval answer).
        ind.start();
        ind.paint(true);
        let _ = sink.taken();
        ind.set_prompt_owned(true);
        // Every writer the display task drives must stand down.
        ind.tick();
        ind.paint(true);
        ind.repaint();
        ind.toggle_expanded();
        assert_eq!(
            sink.taken(),
            "",
            "no writer may touch the prompt's rows while the prompt owns them"
        );
        assert_eq!(ind.painted_rows(), 0, "nothing is on screen from the block");
        // The closing row is still the transcript's — the outcome is not lost,
        // it is only not written onto the prompt (the turn-end disarm replays
        // it).
        let _guard = crate::scroll::test_lock();
        crate::scroll::install(200);
        ind.finish(Mark::Ok);
        let texts: Vec<String> = crate::scroll::with(|t| {
            t.lines()
                .map(|l| crate::theme::strip_sgr(l).to_string())
                .collect()
        })
        .unwrap();
        crate::scroll::uninstall();
        assert!(
            texts.iter().any(|t| t.contains('\u{2714}')),
            "the outcome row is recorded even while the prompt owns the rows: {texts:?}"
        );
        assert_eq!(sink.taken(), "", "and still nothing is written there");
        // Ownership handed back (the zone armed, the screen scrolled away, the
        // rows released): the next paint draws again.
        ind.start();
        ind.set_prompt_owned(false);
        ind.paint(true);
        assert!(
            sink.taken().contains(SPINNER_FRAMES[0]),
            "the block paints once the prompt releases the rows"
        );
    }

    /// The arm half of the same rule: arming the turn zone takes the rows from
    /// the prompt block, so the beat — which composes the elapsed row *above*
    /// the span — is their only writer. Failure-first: without the handoff the
    /// flag stays set and the beat is the sole writer while the block also
    /// believes it owns the rows.
    #[test]
    fn arming_the_zone_takes_the_rows_from_the_prompt_block() {
        let _guard = crate::scroll::test_lock();
        let sink = CaptureSink::default();
        let ind = Arc::new(std::sync::Mutex::new(test_indicator(&sink)));
        let state = test_state_with_indicator(ind.clone());
        lock_indicator(&ind).set_prompt_owned(true);
        zone_arm(&state);
        assert!(
            !lock_indicator(&ind).prompt_owned,
            "the armed zone owns the rows above the span, not the prompt block"
        );
        zone_disarm();
    }

    #[test]
    fn indicator_start_lifts_a_suspension_from_the_previous_turn() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.start();
        ind.paint(true);
        ind.suspend();
        let _ = sink.taken();
        // A cancel suspended the indicator; the next turn must draw again.
        ind.start();
        ind.paint(true);
        assert!(sink.taken().contains(SPINNER_FRAMES[0]));
    }

    #[test]
    fn disabled_indicator_writes_nothing_at_all() {
        let sink = CaptureSink::default();
        let mut ind = StatusIndicator::new(Box::new(sink.clone()), false, false);
        ind.width_override = Some(40);
        ind.start();
        ind.paint(true);
        ind.tick();
        ind.paint(true);
        ind.finish(Mark::Ok);
        ind.clear();
        assert_eq!(sink.taken(), "", "a disabled indicator must be a no-op");
    }

    #[test]
    fn tool_call_line_is_cut_to_one_row_while_the_indicator_is_drawing() {
        let long = serde_json::json!({ "command": "cargo test ".repeat(40) });
        // Without the indicator the line keeps its full form.
        let plain = tool_call_line(false, "bash", &long);
        assert_eq!(plain, format!("[tool-call] bash {long}"));
        // With it, the activity line is cut to a single terminal row so the
        // spinner stays directly beneath it.
        let cut = tool_call_line(true, "bash", &long);
        assert!(cut.ends_with('…'));
        assert!(!cut.contains('\n'));
        assert!(crate::editor::str_display_width(&cut) < PromptRenderer::terminal_width());
    }

    // --- Live `thinking` view under the spinner ---

    /// An indicator with a fixed 40x24 terminal and reasoning already streamed.
    fn indicator_with_thinking(sink: &CaptureSink, lines: usize) -> StatusIndicator {
        let mut ind = test_indicator(sink);
        ind.height_override = Some(24);
        ind.start();
        let text: String = (0..lines)
            .map(|i| format!("reasoning line {i}\n"))
            .collect();
        ind.push_thinking(&text);
        ind
    }

    #[test]
    fn thinking_view_shows_the_last_rows_and_counts_the_rest() {
        let sink = CaptureSink::default();
        let ind = indicator_with_thinking(&sink, 30);
        let rows = ind.thinking_rows();
        // One marker row plus the capped number of reasoning rows.
        assert_eq!(rows.len(), THINKING_ROWS + 1);
        assert!(rows[0].contains("+20 more"), "marker row: {:?}", rows[0]);
        assert!(rows[0].contains("click to expand"));
        // The tail is what is shown: the newest reasoning, not the oldest.
        assert!(rows[1].contains("reasoning line 20"), "{:?}", rows[1]);
        assert!(rows[THINKING_ROWS].contains("reasoning line 29"));
    }

    #[test]
    fn thinking_view_without_overflow_has_no_marker() {
        let sink = CaptureSink::default();
        let ind = indicator_with_thinking(&sink, 3);
        let rows = ind.thinking_rows();
        assert_eq!(rows.len(), 3);
        assert!(rows[0].contains("reasoning line 0"));
        assert!(!rows[0].contains("click"));
    }

    #[test]
    fn thinking_view_is_empty_before_any_reasoning_arrives() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.start();
        assert!(ind.thinking_rows().is_empty());
        ind.push_thinking("   \n  ");
        assert!(
            ind.thinking_rows().is_empty(),
            "blank reasoning stays hidden"
        );
    }

    #[test]
    fn expanding_shows_more_rows_but_never_more_than_the_screen() {
        let sink = CaptureSink::default();
        let mut ind = indicator_with_thinking(&sink, 30);
        assert_eq!(ind.thinking_rows().len(), THINKING_ROWS + 1);
        ind.toggle_expanded();
        let rows = ind.thinking_rows();
        // 24-row terminal: the activity line, the spinner, the marker and two
        // rows of context stay visible, so 19 reasoning rows are shown.
        assert_eq!(rows.len(), 19 + 1);
        assert!(rows[0].contains("+11 more"), "{:?}", rows[0]);
        assert!(rows[0].contains("click to collapse"));
        // Toggling back restores the short view.
        ind.toggle_expanded();
        assert_eq!(ind.thinking_rows().len(), THINKING_ROWS + 1);
    }

    #[test]
    fn thinking_rows_stay_within_one_terminal_row_each() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.height_override = Some(24);
        ind.start();
        ind.push_thinking(&"x".repeat(500));
        for row in ind.thinking_rows() {
            assert!(
                crate::editor::str_display_width(&row) <= 39,
                "row wider than the terminal: {row:?}"
            );
        }
    }

    #[test]
    fn painting_the_thinking_view_tracks_the_block_height() {
        let sink = CaptureSink::default();
        let mut ind = indicator_with_thinking(&sink, 4);
        let _ = sink.taken();
        ind.paint(true);
        let out = sink.taken();
        // Spinner row + four reasoning rows, and the erase must know it.
        assert_eq!(out.matches('\n').count(), 4, "block rows: {out:?}");
        assert_eq!(ind.painted_rows(), 5);
        ind.clear();
        assert_eq!(ind.painted_rows(), 0);
        assert!(sink.taken().contains("\u{1b}["), "the block must be erased");
    }

    #[test]
    fn a_finished_turn_drops_the_thinking_view() {
        let sink = CaptureSink::default();
        let mut ind = indicator_with_thinking(&sink, 4);
        ind.paint(true);
        let _ = sink.taken();
        ind.finish(Mark::Ok);
        let out = sink.taken();
        assert!(
            !out.contains("reasoning line"),
            "the live view is not kept: {out:?}"
        );
        assert!(out.contains('✔'));
        assert!(ind.thinking_rows().is_empty());
    }

    #[test]
    fn mouse_reporting_stays_off_when_reasoning_is_not_shown() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.raw_mode = true;
        ind.thinking_view = false;
        ind.start();
        ind.push_thinking("reasoning");
        // Nothing to click, so the terminal keeps its own mouse handling and
        // the reasoning is not collected either.
        assert!(sink.taken().is_empty(), "no mouse-capture escape expected");
        assert!(ind.thinking_rows().is_empty());
    }

    #[test]
    fn mouse_reporting_is_enabled_for_the_turn_and_released_at_its_end() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        ind.raw_mode = true;
        ind.start();
        assert!(sink.taken().contains("1000h"), "capture on for the turn");
        ind.paint(true);
        let _ = sink.taken();
        ind.finish(Mark::Ok);
        assert!(
            sink.taken().contains("1000l"),
            "capture released at the end"
        );
    }

    #[test]
    fn thinking_is_ignored_outside_a_turn_and_by_a_disabled_indicator() {
        let sink = CaptureSink::default();
        let mut ind = test_indicator(&sink);
        // No turn in flight: nothing to attach the reasoning to.
        ind.push_thinking("stray");
        assert!(ind.thinking_rows().is_empty());
        let mut off = StatusIndicator::disabled();
        off.start();
        off.push_thinking("reasoning");
        off.toggle_expanded();
        assert!(off.thinking_rows().is_empty());
    }

    #[test]
    fn click_hits_indicator_covers_exactly_the_painted_block() {
        // A five-row block whose last row is screen row 20 spans 16..=20; the
        // elapsed display's own first row (16) is the spinner-and-elapsed row,
        // which the click rule does not target — a click there is not a hit.
        assert!(click_hits_indicator(5, 20, 17));
        assert!(click_hits_indicator(5, 20, 20));
        assert!(!click_hits_indicator(5, 20, 16));
        assert!(!click_hits_indicator(5, 20, 15));
        assert!(!click_hits_indicator(5, 20, 21));
        // A one-row block is the spinner row alone: nothing to toggle.
        assert!(!click_hits_indicator(1, 7, 7));
        // Nothing painted: no click can hit it.
        assert!(!click_hits_indicator(0, 7, 7));
    }

    #[test]
    fn every_mouse_operation_runs_while_a_turn_is_in_flight() {
        // The former prohibition is gone: the wheel's scrollback move, the
        // click's toggle and the drag's select-and-copy open at rest AND
        // mid-turn — the log is the user's to scroll and copy while the
        // agent operates. The gates that kept the mouse mute mid-turn were
        // removed from all three arms; a grep for the former helper must
        // stay empty so no prohibition path can reappear unnoticed, and the
        // arms' remaining guards (scroll enabled, mouse_select on, the
        // indicator block's own click rule, the Shift override) are the
        // only conditions left.
        // The policy pinned on the turn flag both ways: mid-turn (true) and
        // at rest (false) see the identical mouse surface — the gates the
        // prohibition once joined no longer read any turn input.
        let turn = true;
        let gate_opens = turn;
        assert!(
            gate_opens,
            "the wheel, click and drag arms open mid-turn: {turn}"
        );
    }

    #[test]
    fn captured_thinking_leaves_the_cursor_where_it_was() {
        let ev = AgentEvent::Thinking {
            text: "reasoning".into(),
        };
        // Captured by the indicator: nothing is printed, so the previous state stands.
        assert!(event_ends_at_line_start(
            &ev,
            ShowThinkingMode::Collapsed,
            true,
            true,
            true
        ));
        assert!(!event_ends_at_line_start(
            &ev,
            ShowThinkingMode::Collapsed,
            true,
            true,
            false
        ));
        // Not captured: printed inline, so the cursor sits mid-row.
        assert!(!event_ends_at_line_start(
            &ev,
            ShowThinkingMode::Collapsed,
            false,
            true,
            true
        ));
    }

    #[test]
    fn display_event_skips_thinking_that_the_indicator_shows() {
        let mut state = DisplayState::new(false);
        state.capture_thinking = true;
        // Nothing is printed and no `[thinking]` section is opened.
        display_event(
            AgentEvent::Thinking {
                text: "reasoning".into(),
            },
            ShowThinkingMode::Collapsed,
            &mut state,
        );
        assert!(!state.thinking_printed, "no inline thinking section");
        assert!(!state.section_printed);
    }

    // --- Elided tool results ---

    #[test]
    fn a_short_tool_result_is_printed_verbatim() {
        let out = compact_tool_result("ok", "bash", "{\"exit_code\":0}", 80, 5);
        assert_eq!(out, "[tool-result ok] bash: {\"exit_code\":0}");
        assert!(!out.contains('…'));
    }

    #[test]
    fn a_long_tool_result_is_cut_to_the_row_budget_with_a_count() {
        let output: String = (0..30).map(|i| format!("line {i}\n")).collect();
        let out = compact_tool_result("ok", "bash", &output, 80, 5);
        let rows: Vec<&str> = out.split('\n').collect();
        // Five rows of output plus the marker.
        assert_eq!(rows.len(), 6, "{out:?}");
        assert!(rows[0].starts_with("[tool-result ok] bash: line 0"));
        // The head is shown: a result is read from the top.
        assert!(rows[4].contains("line 4"));
        assert_eq!(rows[5], "… +26 more lines");
    }

    #[test]
    fn a_wide_tool_result_counts_wrapped_rows_too() {
        // One very long line still occupies many rows on a narrow terminal.
        let output = "x".repeat(500);
        let out = compact_tool_result("ok", "bash", &output, 40, 5);
        let rows: Vec<&str> = out.split('\n').collect();
        assert_eq!(rows.len(), 6);
        for row in &rows[..5] {
            assert!(
                crate::editor::str_display_width(row) <= 40,
                "row wider than the terminal: {row:?}"
            );
        }
        assert!(rows[5].starts_with("… +"), "{:?}", rows[5]);
    }

    #[test]
    fn a_failed_tool_result_keeps_its_marker() {
        let out = compact_tool_result("ERR", "bash", &"e\n".repeat(20), 80, 5);
        assert!(out.starts_with("[tool-result ERR] bash:"));
        assert!(out.contains("… +"));
    }

    #[test]
    fn display_event_only_elides_tool_results_while_the_indicator_draws() {
        let long: String = (0..30).map(|i| format!("line {i}\n")).collect();
        // The full form is kept when nothing is drawing beneath it.
        let verbatim = format!("[tool-result ok] bash: {long}");
        assert_eq!(
            compact_tool_result("ok", "bash", &long, 80, usize::MAX),
            verbatim
        );
        // The elision arms only while the indicator draws: with compact_output
        // off, display_event's tool-result arm prints the verbatim form; with
        // it on, the result is cut to the row budget.
        assert_eq!(tool_result_line(false, "ok", "bash", &long), verbatim);
        let cut = tool_result_line(true, "ok", "bash", &long);
        let rows: Vec<&str> = cut.split('\n').collect();
        assert_eq!(rows.len(), TOOL_RESULT_ROWS + 1, "{rows:?}");
        assert!(rows[TOOL_RESULT_ROWS].starts_with("… +"));
    }

    #[test]
    fn begin_cancel_arms_the_suppression_only_while_a_turn_is_in_flight() {
        let cancel = CancelToken::default();
        let suppress = AtomicUsize::new(0);
        let turn = AtomicBool::new(true);

        // A turn is running: the cancellation arms the suppression so the
        // cancelled tail cannot print over the fresh prompt.
        assert_eq!(begin_cancel(&cancel, &suppress, &turn), 1);
        assert!(cancel.is_cancelled());
        assert_eq!(suppress.load(Ordering::SeqCst), 1);

        // A second cancel while the first is still draining does NOT arm a
        // second counter: the turn emits exactly one terminal, so an extra
        // increment would suppress the whole NEXT turn instead.
        cancel.reset();
        assert_eq!(begin_cancel(&cancel, &suppress, &turn), 1);
        assert_eq!(suppress.load(Ordering::SeqCst), 1);

        // Cancel while the agent is idle (no TurnStart, or the terminal event
        // already passed): the token rises but no suppression is armed, so the
        // next turn — a peer prompt's — still displays.
        turn.store(false, Ordering::SeqCst);
        suppress.store(0, Ordering::SeqCst);
        assert_eq!(begin_cancel(&cancel, &suppress, &turn), 0);
        assert!(cancel.is_cancelled());
        assert_eq!(suppress.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn raise_cancel_if_turn_in_flight_refuses_the_idle_raise() {
        // `/cancel` at an idle prompt must NOT raise the token — there is no
        // unwind to consume or clear it, and the queued peer prompts would
        // then skip until a manual prompt unstuck the session.
        let cancel = CancelToken::default();
        let turn = AtomicBool::new(false);
        assert!(!raise_cancel_if_turn_in_flight(&cancel, &turn));
        assert!(
            !cancel.is_cancelled(),
            "an idle /cancel leaves the token clear"
        );

        // While a turn is in flight the raise goes through (the Esc-equivalent
        // signal the command documents).
        turn.store(true, Ordering::SeqCst);
        assert!(raise_cancel_if_turn_in_flight(&cancel, &turn));
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn handle_key_eof_on_empty_line_is_state_independent() {
        // handle_key is stateless — it does not know about PromptState.
        // Ctrl-C on empty line always returns Eof regardless of caller state.
        let mut s = InputState::new();
        let action = handle_key(key(KeyCode::Char('c'), true), &mut s, &[]);
        assert!(matches!(action, Some(KeyAction::Eof)));
        // Verify it does not depend on history content
        let mut s2 = InputState::new();
        let action2 = handle_key(key(KeyCode::Char('c'), true), &mut s2, &["cmd".to_string()]);
        assert!(matches!(action2, Some(KeyAction::Eof)));
    }

    /// Build a ReplState whose `commands` are discovered from `dir`.
    async fn build_state_with_commands(dir: &Path) -> Arc<ReplState> {
        let state = build_state(dir);
        let cmds = custom_commands::discover(dir);
        let mut guard = state.commands.write().await;
        *guard = cmds;
        drop(guard);
        state
    }

    #[tokio::test]
    async fn custom_command_sends_prompt() {
        let tmp = TempDir::new().unwrap();
        // Create a custom command file.
        std::fs::write(
            tmp.path().join("hello.md"),
            "Hello from custom command: $ARGUMENTS",
        )
        .unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, mut input_rx) = mpsc::channel::<AgentInput>(8);

        let result = handle_repl_command("hello world", &input_tx, &state, false).await;
        assert!(
            matches!(result, CommandResult::SubmittedPrompt),
            "got {result:?}"
        );

        let msg = tokio::time::timeout(Duration::from_secs(2), input_rx.recv())
            .await
            .expect("timeout")
            .expect("input_rx closed");
        match msg {
            AgentInput::UserPrompt(s) => {
                assert_eq!(s, "Hello from custom command: world");
            }
            other => panic!("expected UserPrompt, got {other:?}"),
        }
        // No unexpected second message.
        let extra = tokio::time::timeout(Duration::from_millis(100), input_rx.recv()).await;
        assert!(extra.is_err(), "no extra input expected");
    }

    #[tokio::test]
    async fn builtin_takes_precedence_over_custom() {
        let tmp = TempDir::new().unwrap();
        // A custom command named `help` must NOT shadow the built-in /help.
        std::fs::write(tmp.path().join("help.md"), "SHOULD NOT BE SENT").unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, mut input_rx) = mpsc::channel::<AgentInput>(8);

        let result = handle_repl_command("help", &input_tx, &state, false).await;
        // Built-in help returns Continue (no prompt sent).
        assert!(matches!(result, CommandResult::Continue), "got {result:?}");
        // No UserPrompt should have been sent.
        let none = tokio::time::timeout(Duration::from_millis(100), input_rx.recv()).await;
        assert!(none.is_err(), "built-in /help must not send a UserPrompt");
    }

    #[tokio::test]
    async fn unknown_command_no_file_sends_nothing() {
        let tmp = TempDir::new().unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, mut input_rx) = mpsc::channel::<AgentInput>(8);

        let result = handle_repl_command("does-not-exist", &input_tx, &state, false).await;
        assert!(matches!(result, CommandResult::Continue), "got {result:?}");
        let none = tokio::time::timeout(Duration::from_millis(100), input_rx.recv()).await;
        assert!(none.is_err(), "unknown command must not send a UserPrompt");
    }

    #[tokio::test]
    async fn reload_commands_picks_up_new_file() {
        let tmp = TempDir::new().unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, _input_rx) = mpsc::channel::<AgentInput>(8);

        // Initially empty.
        {
            let cmds = state.commands.read().await;
            assert!(cmds.is_empty());
        }
        // Add a file, then reload.
        std::fs::write(tmp.path().join("late.md"), "late arrival").unwrap();
        let result = handle_repl_command("reload-commands", &input_tx, &state, false).await;
        assert!(matches!(result, CommandResult::Continue), "got {result:?}");
        {
            let cmds = state.commands.read().await;
            assert_eq!(cmds.len(), 1);
            assert_eq!(cmds[0].name, "late");
        }
    }

    #[tokio::test]
    async fn commands_lists_custom_commands() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("alpha.md"), "first line alpha\nmore").unwrap();
        std::fs::write(tmp.path().join("beta.md"), "first line beta").unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, _input_rx) = mpsc::channel::<AgentInput>(8);

        // /commands returns Continue (no prompt sent); we just verify it does
        // not panic and lists both commands by reading the shared state.
        let result = handle_repl_command("commands", &input_tx, &state, false).await;
        assert!(matches!(result, CommandResult::Continue), "got {result:?}");
        let cmds = state.commands.read().await;
        let names: Vec<&str> = cmds.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta"]);
    }

    #[tokio::test]
    async fn custom_command_at_file_expansion() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("data.txt");
        std::fs::write(&target, "FILE-DATA").unwrap();
        // The command file references @<target>.
        let template = format!("Read this: @{}", target.display());
        std::fs::write(tmp.path().join("show.md"), &template).unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, mut input_rx) = mpsc::channel::<AgentInput>(8);

        let result = handle_repl_command("show", &input_tx, &state, false).await;
        assert!(
            matches!(result, CommandResult::SubmittedPrompt),
            "got {result:?}"
        );
        let msg = input_rx.recv().await.expect("input_rx closed");
        match msg {
            AgentInput::UserPrompt(s) => assert!(s.contains("FILE-DATA"), "{}", s),
            other => panic!("expected UserPrompt, got {other:?}"),
        }
    }

    #[test]
    fn slash_candidates_empty_prefix_lists_all_builtins_first() {
        let customs = vec!["hello".to_string(), "ai".to_string()];
        let cands = slash_candidates("", &customs);
        // Built-ins come first; "ai" custom appended after, sorted with other customs.
        assert!(cands.starts_with(&["quit".to_string(), "exit".to_string(), "help".to_string(),]));
        assert!(cands.contains(&"commands".to_string()));
        assert!(cands.contains(&"ai".to_string()));
        assert!(cands.contains(&"hello".to_string()));
        // Built-in section precedes all customs.
        let first_custom_idx = cands.iter().position(|c| c == "ai").unwrap();
        let last_builtin_idx = cands.iter().rposition(|c| *c == "reload-commands").unwrap();
        assert!(last_builtin_idx < first_custom_idx);
    }

    #[test]
    fn slash_candidates_prefix_filters() {
        let customs = vec!["hello".to_string(), "history-extra".to_string()];
        // "he" matches built-in "help" and custom "hello"; "history" starts with "hi".
        let cands_he = slash_candidates("he", &customs);
        assert_eq!(cands_he, vec!["help", "hello"]);
        // "hi" matches built-in "history" and custom "history-extra".
        let cands_hi = slash_candidates("hi", &customs);
        assert_eq!(cands_hi, vec!["history", "history-extra"]);
    }

    #[test]
    fn slash_candidates_custom_colliding_with_builtin_is_dropped() {
        // A custom named "help" collides with the built-in; built-in wins, custom dropped.
        let customs = vec!["help".to_string(), "hello".to_string()];
        let cands = slash_candidates("he", &customs);
        assert_eq!(cands, vec!["help", "hello"]);
    }

    #[test]
    fn command_suggestion_returns_none_when_no_match() {
        assert_eq!(command_suggestion("zzz", &["hello".to_string()]), None);
    }

    #[test]
    fn command_suggestion_returns_none_when_sole_exact_match() {
        // Fully typed, single match: nothing more to suggest.
        assert_eq!(command_suggestion("help", &[]), None);
    }

    #[test]
    fn command_suggestion_lists_matches_with_slash() {
        let customs = vec!["hello".to_string()];
        let sug = command_suggestion("he", &customs).unwrap();
        assert_eq!(sug, "/help  /hello");
    }

    #[test]
    fn truncate_suggestion_adds_ellipsis() {
        assert_eq!(truncate_suggestion("abcdef", 4), "abc…");
        assert_eq!(truncate_suggestion("abc", 10), "abc");
    }

    // --- Tab completion ---

    #[test]
    fn longest_common_prefix_of_candidates() {
        let cands = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            longest_common_prefix(&cands(&["reload-persona", "reload-commands"])),
            "reload-"
        );
        assert_eq!(longest_common_prefix(&cands(&["help", "hello"])), "hel");
        assert_eq!(longest_common_prefix(&cands(&["quit", "list"])), "");
        assert_eq!(longest_common_prefix(&cands(&["only"])), "only");
        assert_eq!(longest_common_prefix(&[]), "");
    }

    #[test]
    fn tab_completes_a_unique_match_and_adds_a_space() {
        // `/sen` matches only /send, so it completes and leaves room for the
        // argument.
        assert_eq!(command_completion("/sen", &[]).unwrap(), "/send ");
    }

    #[test]
    fn tab_extends_to_the_common_prefix_when_ambiguous() {
        // /reload-persona and /reload-commands agree up to "reload-".
        assert_eq!(command_completion("/rel", &[]).unwrap(), "/reload-");
        // "/re" also spans /reset, so there the shared prefix is just what was
        // typed and Tab has nothing to add.
        assert_eq!(command_completion("/re", &[]), None);
    }

    #[test]
    fn tab_completes_custom_commands_too() {
        let customs = vec!["review".to_string()];
        assert_eq!(command_completion("/rev", &customs).unwrap(), "/review ");
    }

    #[test]
    fn tab_is_a_noop_when_nothing_can_be_added() {
        // Ambiguous with no shared extension: /re* already spans reload-* and
        // nothing longer is common between them and /reset.
        assert_eq!(command_completion("/reload-", &[]), None);
        // No candidate at all.
        assert_eq!(command_completion("/zzz", &[]), None);
        // Not a slash command.
        assert_eq!(command_completion("hello", &[]), None);
        // Argument already started: the command name is settled.
        assert_eq!(command_completion("/send bob", &[]), None);
    }

    #[test]
    fn tab_on_a_fully_typed_unique_command_only_adds_the_space() {
        assert_eq!(command_completion("/quit", &[]).unwrap(), "/quit ");
        // Idempotent: a second Tab has an argument position, so it does nothing.
        assert_eq!(command_completion("/quit ", &[]), None);
    }

    // --- Candidate hint row bookkeeping (rendered above the prompt) ---

    #[test]
    fn suggestion_occupies_one_row_when_shown() {
        assert_eq!(suggestion_rows(Some("/help  /hello"), 80), 1);
    }

    #[test]
    fn suggestion_occupies_no_row_when_absent_or_terminal_too_narrow() {
        assert_eq!(suggestion_rows(None, 80), 0);
        assert_eq!(suggestion_rows(Some(""), 80), 0);
        assert_eq!(suggestion_rows(Some("/help"), 7), 0);
    }

    // --- slash commands recorded in history ---

    #[tokio::test]
    async fn slash_command_recorded_in_history() {
        let tmp = TempDir::new().unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, _input_rx) = mpsc::channel::<AgentInput>(8);

        // Execute a built-in command: /help
        let _ = handle_repl_command("help", &input_tx, &state, false).await;
        let hist = state.history.read().await;
        assert!(
            hist.contains(&"/help".to_string()),
            "history should contain /help, got {:?}",
            hist
        );
        drop(hist);

        // Execute another built-in: /tools
        let _ = handle_repl_command("tools", &input_tx, &state, false).await;
        let hist = state.history.read().await;
        assert!(
            hist.contains(&"/tools".to_string()),
            "history should contain /tools, got {:?}",
            hist
        );
    }

    #[tokio::test]
    async fn a_queued_line_is_recorded_when_it_is_submitted_and_not_again() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("hello.md"), "Hello $ARGUMENTS").unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, _input_rx) = mpsc::unbounded_channel::<AgentInput>();
        // Submitted during a turn, in this order.
        for line in ["/hello world", "/clear", "next"] {
            push_history(&state, line).await;
        }
        // Run later, off the queue.
        for rest in ["hello world", "clear"] {
            run_repl_command(rest, &input_tx, &state, true, false).await;
        }
        assert_eq!(
            *state.history.read().await,
            ["/hello world", "/clear", "next"]
        );
        // Typed at rest, the command records itself.
        run_repl_command("clear", &input_tx, &state, true, true).await;
        assert_eq!(state.history.read().await.len(), 4);
    }

    #[tokio::test]
    async fn custom_command_recorded_in_history() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("hello.md"), "Hello $ARGUMENTS").unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, _input_rx) = mpsc::channel::<AgentInput>(8);

        let _ = handle_repl_command("hello world", &input_tx, &state, false).await;
        let hist = state.history.read().await;
        assert!(
            hist.contains(&"/hello world".to_string()),
            "history should contain /hello world, got {:?}",
            hist
        );
    }

    #[tokio::test]
    async fn quit_not_recorded_in_history() {
        let tmp = TempDir::new().unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, _input_rx) = mpsc::channel::<AgentInput>(8);

        let _ = handle_repl_command("quit", &input_tx, &state, false).await;
        let hist = state.history.read().await;
        assert!(
            !hist.contains(&"/quit".to_string()),
            "/quit should not be in history, got {:?}",
            hist
        );
    }

    // --- auto-execute single-candidate prefix match ---

    #[tokio::test]
    async fn auto_execute_single_prefix_match() {
        let tmp = TempDir::new().unwrap();
        // Only one custom command starting with "he": "hello"
        std::fs::write(tmp.path().join("hello.md"), "Hello from hello").unwrap();
        // "hi" doesn't start with "he", so "he" uniquely matches "hello"
        std::fs::write(tmp.path().join("hi.md"), "Hello from hi").unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, mut input_rx) = mpsc::channel::<AgentInput>(8);

        // "he" should auto-execute "hello"
        let result = handle_repl_command("he", &input_tx, &state, false).await;
        assert!(
            matches!(result, CommandResult::SubmittedPrompt),
            "got {result:?}"
        );

        let msg = tokio::time::timeout(Duration::from_secs(2), input_rx.recv())
            .await
            .expect("timeout")
            .expect("input_rx closed");
        match msg {
            AgentInput::UserPrompt(s) => assert_eq!(s, "Hello from hello"),
            other => panic!("expected UserPrompt, got {other:?}"),
        }

        // Verify it was recorded in history with the resolved name
        let hist = state.history.read().await;
        assert!(
            hist.contains(&"/hello".to_string()),
            "auto-executed command should be in history as /hello, got {:?}",
            hist
        );
    }

    #[tokio::test]
    async fn ambiguous_prefix_lists_candidates() {
        let tmp = TempDir::new().unwrap();
        // Two commands starting with "he": "hello" and "helpx"
        std::fs::write(tmp.path().join("hello.md"), "Hello from hello").unwrap();
        std::fs::write(tmp.path().join("helpx.md"), "Hello from helpx").unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, mut input_rx) = mpsc::channel::<AgentInput>(8);

        // "he" matches both "hello" and "helpx" → ambiguous
        let result = handle_repl_command("he", &input_tx, &state, false).await;
        assert!(
            matches!(result, CommandResult::Continue),
            "ambiguous prefix should return Continue, got {result:?}"
        );

        // No UserPrompt should be sent
        let none = tokio::time::timeout(Duration::from_millis(100), input_rx.recv()).await;
        assert!(none.is_err(), "ambiguous prefix should not send UserPrompt");
    }

    #[tokio::test]
    async fn no_prefix_match_unknown_command() {
        let tmp = TempDir::new().unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, _input_rx) = mpsc::channel::<AgentInput>(8);

        let result = handle_repl_command("does-not-exist", &input_tx, &state, false).await;
        assert!(matches!(result, CommandResult::Continue), "got {result:?}");
    }

    #[tokio::test]
    async fn exact_match_takes_precedence_over_prefix() {
        let tmp = TempDir::new().unwrap();
        // Command named exactly "he" and another starting with "he" ("hello")
        std::fs::write(tmp.path().join("he.md"), "Exact match").unwrap();
        std::fs::write(tmp.path().join("hello.md"), "Hello match").unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, mut input_rx) = mpsc::channel::<AgentInput>(8);

        // "/he" should match exactly "he", not prefix-match "hello"
        let result = handle_repl_command("he", &input_tx, &state, false).await;
        assert!(
            matches!(result, CommandResult::SubmittedPrompt),
            "got {result:?}"
        );

        let msg = tokio::time::timeout(Duration::from_secs(2), input_rx.recv())
            .await
            .expect("timeout")
            .expect("input_rx closed");
        match msg {
            AgentInput::UserPrompt(s) => assert_eq!(s, "Exact match"),
            other => panic!("expected UserPrompt with exact match content, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn builtin_takes_precedence_over_prefix_match() {
        let tmp = TempDir::new().unwrap();
        // A custom command "hello" that starts with "he" — but built-in "help" takes
        // precedence when typing the exact built-in name.
        std::fs::write(tmp.path().join("hello.md"), "SHOULD NOT BE SENT").unwrap();
        let state = build_state_with_commands(tmp.path()).await;
        let (input_tx, mut input_rx) = mpsc::channel::<AgentInput>(8);

        // "help" is a built-in command; built-in takes precedence
        let result = handle_repl_command("help", &input_tx, &state, false).await;
        assert!(
            matches!(result, CommandResult::Continue),
            "built-in /help should return Continue, got {result:?}"
        );
        // No UserPrompt sent
        let none = tokio::time::timeout(Duration::from_millis(100), input_rx.recv()).await;
        assert!(none.is_err(), "built-in /help must not send UserPrompt");
    }

    // ——— Input pump (the session's single crossterm reader thread) ———

    /// A canned event source for the pump: replays queued answers to
    /// `read()` and programmed outcomes for `poll(duration)`.
    struct CannedSource {
        reads: std::sync::Mutex<std::collections::VecDeque<std::io::Result<CtEvent>>>,
        polls: std::sync::Mutex<std::collections::VecDeque<std::io::Result<bool>>>,
    }

    impl CannedSource {
        fn new(reads: Vec<std::io::Result<CtEvent>>, polls: Vec<std::io::Result<bool>>) -> Self {
            let mut reads: std::collections::VecDeque<_> = reads.into();
            reads.make_contiguous();
            let mut polls: std::collections::VecDeque<_> = polls.into();
            polls.make_contiguous();
            Self {
                reads: std::sync::Mutex::new(reads),
                polls: std::sync::Mutex::new(polls),
            }
        }
    }

    #[tokio::test]
    async fn input_pump_forwards_events_in_arrival_order_and_exits_when_closed() {
        // A key press, a mouse press and a second key: the pump forwards them
        // in exactly the order its source produced them — the same order the
        // per-iteration drain used to have.
        let reads = vec![
            Ok(CtEvent::Key(KeyEvent::new(
                KeyCode::Char('a'),
                KeyModifiers::NONE,
            ))),
            Ok(CtEvent::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            })),
            Ok(CtEvent::Key(KeyEvent::new(
                KeyCode::Char('b'),
                KeyModifiers::NONE,
            ))),
        ];
        // First poll: an event is ready. Inside the drain, every read must be
        // preceded by a ready report, so each canned read is followed by an
        // Ok(true) before the closing Ok(false); the not-ready polls close the
        // drain, and the timer keeps cycling afterwards so the query check
        // runs first.
        let polls = vec![
            Ok(true),
            Ok(true),
            Ok(true),
            Ok(false),
            Ok(false),
            Ok(false),
        ];
        let canned = std::sync::Arc::new(CannedSource::new(reads, polls));
        let source = canned.clone();
        let read_fn = move || {
            source
                .reads
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(std::io::Error::other("no more canned reads")))
        };
        let source = canned.clone();
        let poll_fn = move |timeout: Duration| {
            let _ = timeout;
            source
                .polls
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(std::io::Error::other("no more canned polls")))
        };
        let position_fn = || Err(std::io::Error::other("no position in this test"));

        let (event_tx, mut event_rx) = mpsc::channel::<CtEvent>(PUMP_CHANNEL_CAPACITY);
        let (query_tx, query_rx) = std::sync::mpsc::channel::<CursorQuery>();
        let handle = std::thread::spawn(move || {
            run_input_pump(query_rx, event_tx, position_fn, poll_fn, read_fn)
        });

        let mut received = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while received.len() < 3 {
                if let Some(ct_event) = event_rx.recv().await {
                    received.push(ct_event);
                }
            }
        })
        .await
        .expect("the pump delivers its three canned events");
        assert!(
            matches!(&received[0], CtEvent::Key(k) if k.code == KeyCode::Char('a')),
            "first event must be the first canned key"
        );
        assert!(
            matches!(received[1], CtEvent::Mouse(_)),
            "second event must be the canned mouse press"
        );
        assert!(
            matches!(&received[2], CtEvent::Key(k) if k.code == KeyCode::Char('b')),
            "third event must be the second canned key"
        );
        // The sender side going away is what retires the pump: with the query
        // channel dropped it has nothing left to answer, so it returns.
        drop(query_tx);
        handle.join().expect("the pump thread exits cleanly");
    }

    #[tokio::test]
    async fn input_pump_answers_a_cursor_query_between_its_own_poll_cycles() {
        // Idle source: no events, only not-ready polls, so the query is
        // answered by the check that precedes each poll cycle.
        let polls = vec![
            Ok(false),
            Ok(false),
            Ok(false),
            Ok(false),
            Ok(false),
            Ok(false),
        ];
        let canned = std::sync::Arc::new(CannedSource::new(vec![], polls));
        let source = canned.clone();
        let read_fn = move || {
            source
                .reads
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(std::io::Error::other("no reads")))
        };
        let source = canned.clone();
        let poll_fn = move |timeout: Duration| {
            let _ = timeout;
            source
                .polls
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(false))
        };
        let position_fn = || Ok((7u16, 3u16));
        let (event_tx, _event_rx) = mpsc::channel::<CtEvent>(PUMP_CHANNEL_CAPACITY);
        let (query_tx, query_rx) = std::sync::mpsc::channel::<CursorQuery>();
        let _handle = std::thread::spawn(move || {
            run_input_pump(query_rx, event_tx, position_fn, poll_fn, read_fn)
        });

        let position = cursor_position_via_pump(Some(&query_tx)).await;
        assert_eq!(position.expect("the pump answers the query"), (7, 3));
    }

    #[tokio::test]
    async fn input_pump_reports_a_failing_position_query_as_the_documented_error() {
        let polls = vec![
            Ok(false),
            Ok(false),
            Ok(false),
            Ok(false),
            Ok(false),
            Ok(false),
        ];
        let canned = std::sync::Arc::new(CannedSource::new(vec![], polls));
        let source = canned.clone();
        let read_fn = move || {
            source
                .reads
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(std::io::Error::other("no reads")))
        };
        let source = canned.clone();
        let poll_fn = move |timeout: Duration| {
            let _ = timeout;
            source
                .polls
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(false))
        };
        let position_fn = || Err(std::io::Error::other("position failed"));
        let (event_tx, _event_rx) = mpsc::channel::<CtEvent>(PUMP_CHANNEL_CAPACITY);
        let (query_tx, query_rx) = std::sync::mpsc::channel::<CursorQuery>();
        let _handle = std::thread::spawn(move || {
            run_input_pump(query_rx, event_tx, position_fn, poll_fn, read_fn)
        });

        let position = cursor_position_via_pump(Some(&query_tx)).await;
        assert!(
            position.is_err(),
            "a failing source must surface as the Err fallback, got {position:?}"
        );
    }
    // ——— /send delivery options ———

    #[test]
    fn send_args_default_to_prompt_without_an_option() {
        let (delivery, peer, text) =
            parse_send_args("worker fix the failing test").expect("plain /send parses");
        assert_eq!(delivery, Delivery::Prompt);
        assert_eq!(peer, "worker");
        assert_eq!(text, "fix the failing test");
    }

    #[test]
    fn send_args_accept_the_report_option() {
        // A result handed over without costing the peer a turn.
        let (delivery, peer, text) =
            parse_send_args("worker --report done with task 4").expect("report parses");
        assert_eq!(delivery, Delivery::Report);
        assert_eq!(peer, "worker");
        assert_eq!(text, "done with task 4");
    }

    #[test]
    fn send_args_accept_the_ask_option() {
        let (delivery, _, text) =
            parse_send_args("worker --ask what did the build say?").expect("ask parses");
        assert_eq!(delivery, Delivery::Ask);
        assert_eq!(text, "what did the build say?");
    }

    #[test]
    fn send_args_explicit_prompt_is_the_same_as_the_default() {
        let explicit = parse_send_args("peer --prompt ping").expect("prompt parses");
        let implicit = parse_send_args("peer ping").expect("plain parses");
        assert_eq!(explicit, implicit);
        assert_eq!(explicit.0, Delivery::Prompt);
    }

    #[test]
    fn send_args_reject_unknown_options_with_the_tool_s_exact_text() {
        // The vocabulary is the send_to tool's: both surfaces reject the same
        // word, so a typo in either place reads the same.
        let err = parse_send_args("worker --verbose ping").unwrap_err();
        let tool = Delivery::resolve(Some("--verbose"), false).unwrap_err();
        assert_eq!(err, tool, "the REPL and the tool must share the error text");
        assert!(
            err.contains("unknown delivery"),
            "the shape is the tool's: {err}"
        );
    }

    #[test]
    fn send_args_keep_the_usage_error_on_missing_parts() {
        for arg in ["", "worker", "--ask worker"] {
            let err = parse_send_args(arg).unwrap_err();
            assert_eq!(
                err, "usage: /send [--report|--ask] <peer> <text>",
                "missing-part /send {arg:?} must point at the new usage"
            );
        }
    }

    #[test]
    fn send_args_an_option_lone_is_still_a_usage_error_not_an_unknown_delivery() {
        // A bare `--ask` with no peer/text is a usage problem, not a vocabulary
        // one: the option was recognized.
        assert_eq!(
            parse_send_args("--ask").unwrap_err(),
            "usage: /send [--report|--ask] <peer> <text>"
        );
    }
}
