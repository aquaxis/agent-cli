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

mod banner;
mod display;
mod history;
mod indicator;
mod input_loop;
mod keys;
mod line_loop;
mod logo;
mod logo_anim;
use self::logo_anim::*;
pub use logo::theme_names as logo_themes;
/// The values `[ui] logo_animation` accepts, for `doctor`.
pub fn logo_animations() -> [&'static str; 6] {
    logo::ANIMATION_SETTINGS
}
mod output;
mod overlay;
mod paint;
mod prompt;
mod pump;
mod raw_loop;
mod record;
mod runners;
mod session;
mod slash;
mod sub_agent;
mod submit;
mod team;
mod zone;

use self::banner::*;
use self::display::*;
use self::history::*;
use self::indicator::*;
use self::input_loop::*;
use self::keys::*;
use self::line_loop::*;
use self::output::*;
use self::overlay::*;
use self::paint::*;
use self::prompt::*;
use self::pump::*;
use self::raw_loop::*;
pub(crate) use self::runners::*;
pub(crate) use self::session::Termination;
use self::session::*;
use self::slash::*;
pub(crate) use self::sub_agent::run_sub_agent;
use self::submit::*;
use self::team::{approved_call_line, Notice, Processes, Team, TeamSetup, TeamView, CLOSE_AT_MOST};
use self::zone::*;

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
    /// `[ui] show_tool_results`: whether a call that `/auto` approved is shown.
    show_tool_calls: bool,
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

/// How long the headless shutdown path waits for the agent task to finish
/// cleanly — cancel the in-flight turn, reply truthfully to queued prompts —
/// before falling back to the abort (`run_headless`). Long enough for a
/// stream/tool call to close; short enough that a `stop` remains prompt.
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn run(config: Config, source: ConfigSource, args: RunArgs) -> Result<()> {
    let session = Session::assemble(config, source, args).await?;
    if *session.shutdown_rx.borrow() {
        session.give_up().await;
        return Ok(());
    }
    let running = session.start();
    wait_for_shutdown(running.shutdown_rx.clone()).await;
    running.end().await;
    Ok(())
}

/// Block until shutdown notification (convergence point for multiple routes)
async fn wait_for_shutdown(mut shutdown_rx: watch::Receiver<bool>) {
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        if shutdown_rx.changed().await.is_err() {
            break;
        }
    }
}

/// An interactive start that is known to the other agents. It can be stopped
/// already, but its conversation has not begun.
struct Session {
    config: Config,
    args: RunArgs,
    /// Whether the prompts go to sub-agents. Decided once, on what the input
    /// loop decides on: its line-oriented form needs an agent in this process.
    two_level: bool,
    who: Identity,
    ipc_server: IpcServer,
    registry_handle: Arc<RegistryHandle>,
    persona: Persona,
    model: String,
    caps: crate::ai::Capabilities,
    /// Whether a sub-agent can go on after a cancelled prompt.
    reuse_after_cancel: bool,
    state: Arc<ReplState>,
    /// The agent that answers in this process; `None` with sub-agents, whose
    /// Team takes the log over.
    agent: Option<Agent>,
    log: Option<ConversationLog>,
    /// Approval channel. Route for agent task to request y/N from input loop.
    approval_tx: mpsc::Sender<ApprovalRequest>,
    approval_rx: mpsc::Receiver<ApprovalRequest>,
    progress_enabled: bool,
    input_tx: mpsc::Sender<AgentInput>,
    input_rx: mpsc::Receiver<AgentInput>,
    /// Shutdown coordination channel. Regardless of whether triggered by `/quit`, EOF, SIGINT,
    /// SIGTERM, SIGHUP or another agent, `shutdown_tx.send(true)` propagates to all tasks.
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    signal_task: tokio::task::JoinHandle<()>,
    ipc_task: tokio::task::JoinHandle<()>,
}

impl Session {
    async fn assemble(mut config: Config, source: ConfigSource, args: RunArgs) -> Result<Self> {
        let two_level = stdin_is_tty() && raw_mode_works();

        config.apply_overrides(args.provider.as_deref(), args.model.as_deref());

        let agents_dir = config.agents_dir()?;
        // The project's own role, if the directory states one. Resolved once, here,
        // so `/reload-persona` keeps reading the directory this session started in.
        let project_persona_path = config::local_persona_candidate();
        let persona = persona_at_start(
            &mut config,
            &args,
            &agents_dir,
            project_persona_path.as_deref(),
        )?;

        // Build provider (pre-connection validation)
        let provider = ai::build(&mut config, &source)?;
        let caps = provider.capabilities();
        let reuse_after_cancel = provider.turn_can_move();
        let model = provider.model().to_string();

        let who = Identity::new(&config, &args)?;
        let team = two_level.then(|| {
            let servers = config.mcp.servers.iter().filter(|s| s.enabled);
            let servers = servers.map(|s| s.name.clone()).collect();
            Arc::new(TeamView::new(who.name.as_deref(), &who.id, servers))
        });

        // From here on there is something to clean up, and connecting the MCP
        // servers below can take long: signals and other agents' requests to
        // stop are heard from the start.
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let signal_task = shut_down_on_signal(shutdown_tx.clone());
        let mut ipc_server = IpcServer::bind(who.socket.clone()).await?;
        let ipc_rx = ipc_server
            .take_rx()
            .expect("IpcServer rx should be available immediately after bind");
        let registry_handle = Arc::new(who.register(&config, &model, &persona).await?);

        // Forward IPC messages to AgentInput (with shutdown monitoring)
        let (input_tx, input_rx) = mpsc::channel::<AgentInput>(32);
        let forward_team = team.clone();
        let ipc_task = tokio::spawn(forward_ipc(
            ipc_rx,
            input_tx.clone(),
            shutdown_tx.clone(),
            shutdown_rx.clone(),
            move || {
                if let Some(team) = &forward_team {
                    team.prompt_sent();
                }
            },
        ));

        // Logging
        let mut log = Some(ConversationLog::open(&config.log_dir()?, &who.id).await?);

        let (tools, tool_names) =
            connect_tools(&config, &persona, two_level, shutdown_rx.clone()).await;

        let history = Agent::build_initial_history(&persona);
        let auto_approve = Arc::new(AtomicBool::new(
            config.runtime.auto_approve_tools || args.auto_approve_tools,
        ));
        // Cancellation plumbing: the token stops the agent, the counter in the
        // state tells the display task how many cancelled turns are still draining.
        let cancel = Arc::new(CancelToken::default());
        let progress_enabled = {
            use std::io::IsTerminal;
            stdin_is_tty() && std::io::stderr().is_terminal() && config.ui.show_progress
        };
        // Colour scheme. Resolved once, separately per stream, so a redirected
        // answer stays plain even while the status display keeps its colour.
        let theme = Theme::from_env(config.ui.color_mode());
        let scroll_enabled = scroll_wanted(&config);
        if scroll_enabled {
            crate::scroll::install(config.ui.scrollback_lines);
        }
        let indicator = progress_indicator(&config, progress_enabled, scroll_enabled, theme);

        let (approval_tx, approval_rx) = mpsc::channel::<ApprovalRequest>(8);

        // Compiled once: a tool call costs a walk of the rule list, never a parse.
        let permissions = Arc::new(crate::permissions::Ruleset::from_config(
            &config.permissions,
        ));
        report_permission_warnings(&permissions, &theme);

        let agent = (!two_level).then(|| Agent {
            id: who.id.clone(),
            group: who.group.clone(),
            persona: persona.clone(),
            provider,
            tools,
            config: config.clone(),
            config_source: source.clone(),
            registry_dir: who.registry_dir.clone(),
            ancestors: who.ancestors.clone(),
            log: log.take(),
            auto_approve: auto_approve.clone(),
            permissions: permissions.clone(),
            cancel: cancel.clone(),
            // Shared with the accept loop's front-door gate; also the Agent's skip
            // condition for its queued prompts (only a genuinely stopping session
            // refuses its queue).
            stopping: ipc_server.stopping(),
            // Interactive only: the REPL keeps waiting for the next line after a
            // turn, so `--exit-when-idle`'s quiet-exit would kill the session
            // between prompts. Only the headless path sets it.
            exit_when_idle: false,
            approval_tx: Some(approval_tx.clone()),
            to_main: None,
            history,
            outcome: crate::ipc::TurnOutcome::Answered,
            cut_off: Vec::new(),
        });

        let history_path = config.log_dir()?.join("history.txt");
        let initial_history = load_history(&history_path);
        let commands_dir = custom_commands::resolve_dir(&config.runtime.commands_dir);
        let initial_commands = custom_commands::discover(&commands_dir);
        let state = Arc::new(ReplState {
            id: who.id.clone(),
            ancestors: who.ancestors.clone(),
            registry_dir: who.registry_dir.clone(),
            agents_dir,
            persona_file_setting: config.runtime.persona_file.clone(),
            cli_persona_path: args.persona.clone(),
            project_persona_path,
            name: who.name.clone(),
            persona: RwLock::new(persona.clone()),
            tool_names,
            history_path,
            history: RwLock::new(initial_history),
            auto_approve,
            permissions,
            cancel,
            suppress: Arc::default(),
            turn_in_flight: Arc::default(),
            turns: Arc::default(),
            show_tool_calls: config.ui.show_tool_results,
            indicator,
            commands_dir,
            commands: RwLock::new(initial_commands),
            config_source: source,
            group: who.group.clone(),
            theme,
            shell: config.shell.clone(),
            scroll: scroll_enabled,
            mouse_select: config.ui.mouse_select,
            copy_command: config.ui.copy_command.clone(),
            team,
        });
        Ok(Self {
            config,
            args,
            two_level,
            who,
            ipc_server,
            registry_handle,
            persona,
            model,
            caps,
            reuse_after_cancel,
            state,
            agent,
            log,
            approval_tx,
            approval_rx,
            progress_enabled,
            input_tx,
            input_rx,
            shutdown_tx,
            shutdown_rx,
            signal_task,
            ipc_task,
        })
    }

    /// End a session that was stopped before its conversation began. The agent
    /// only tells the senders of prompts that came meanwhile.
    async fn give_up(self) {
        self.ipc_server.stopping().store(true, Ordering::SeqCst);
        self.ipc_task.abort();
        let _ = self.ipc_task.await;
        self.signal_task.abort();
        drop(self.input_tx);
        if let Some(agent) = self.agent {
            let (event_tx, _) = mpsc::channel(1);
            let refuse = agent.run(self.input_rx, event_tx);
            let _ = tokio::time::timeout(AGENT_END_LIMIT, refuse).await;
        }
        drop(self.ipc_server);
        self.registry_handle.cleanup();
    }

    /// Print the header and start the tasks.
    fn start(mut self) -> Running {
        let state = self.state.clone();
        let input_tx = self.input_tx.clone();
        let (shutdown_tx, shutdown_rx) = (self.shutdown_tx.clone(), self.shutdown_rx.clone());
        let (event_tx, event_rx) = mpsc::channel::<AgentEvent>(64);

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
        let (notice_tx, notice_rx) = if has_tty {
            let (notice_tx, notice_rx) = mpsc::unbounded_channel::<Notice>();
            (Some(notice_tx), Some(notice_rx))
        } else {
            (None, None)
        };

        let logo_animation = print_header(
            &self.who.id,
            self.who.name.as_deref(),
            &self.config.provider.kind,
            &self.model,
            &self.persona,
            self.caps,
            HeaderColours {
                theme: &state.theme,
                logo_theme: &self.config.ui.logo_theme,
                logo_animation: &self.config.ui.logo_animation,
            },
        );
        // The logo's animation runs on a task of its own, beside the input
        // loop: the prompt is drawn and the keys are read while the logo
        // animates, and nothing after the logo waits for it.
        let logo_task = logo_animation.map(|plan| tokio::spawn(run_logo_animation(plan)));

        // Agent task, or the Team in its place
        let (agent_handle, approval_tx) =
            match (self.agent.take(), state.team.clone(), notice_tx.clone()) {
                (None, Some(view), Some(notices)) => {
                    let log = self.log.take();
                    let setup = self.team_setup(view, log, notices, self.approval_tx.clone());
                    drop(self.approval_tx);
                    let task = tokio::spawn(run_team(Team::new(setup), self.input_rx, event_tx));
                    (task, None)
                }
                (Some(agent), ..) => (
                    tokio::spawn(agent.run(self.input_rx, event_tx)),
                    Some(self.approval_tx),
                ),
                (None, ..) => unreachable!("a terminal has a Team and a notice channel"),
            };

        // Read from stdin (refactored: testable via run_input_loop)
        let stdin_task = tokio::spawn(run_input_loop(
            tokio::io::stdin(),
            state.clone(),
            InputLoopChannels {
                input_tx: input_tx.clone(),
                shutdown_tx: shutdown_tx.clone(),
                shutdown_rx: shutdown_rx.clone(),
                agent_idle_rx,
                approval_rx: self.approval_rx,
                turn_in_flight_rx: Some(turn_in_flight_rx),
                notice_rx,
            },
            true,
        ));

        // Display events. On `Done`, the one event that ends every turn, notify the input
        // loop of idle state. A turn can end without it only if the agent task itself dies;
        // that closes the event channel, the display task ends, and the closed idle channel
        // is what releases the input loop.
        let display_task = tokio::spawn(run_display_task(DisplayTaskArgs {
            event_rx,
            agent_idle_tx,
            display_indicator: state.indicator.clone(),
            display_suppress: state.suppress.clone(),
            display_turn_flag: state.turn_in_flight.clone(),
            turns: state.turns.clone(),
            cancel: state.cancel.clone(),
            turn_in_flight_tx: turn_in_flight_tx.clone(),
            notice_tx,
            show_thinking: self.config.ui.show_thinking_mode(),
            theme: state.theme,
            progress_enabled: self.progress_enabled,
            // The `[tool-call]`/`[tool-result]` screen lines are printed only when
            // `[ui] show_tool_results` keeps them on.
            show_tool_results: self.config.ui.show_tool_results,
            has_tty,
        }));

        Running {
            two_level: self.two_level,
            socket: self.who.socket,
            ipc_server: self.ipc_server,
            registry_handle: self.registry_handle,
            input_tx,
            _shutdown_tx: shutdown_tx,
            shutdown_rx,
            _turn_in_flight_tx: turn_in_flight_tx,
            _approval_tx: approval_tx,
            agent_handle,
            signal_task: self.signal_task,
            ipc_task: self.ipc_task,
            stdin_task,
            display_task,
            logo_task,
        }
    }

    fn team_setup(
        &self,
        view: Arc<TeamView>,
        log: Option<ConversationLog>,
        notices: mpsc::UnboundedSender<Notice>,
        approvals: mpsc::Sender<ApprovalRequest>,
    ) -> TeamSetup {
        TeamSetup {
            crew: Arc::new(Processes {
                state: self.state.clone(),
                provider: self.args.provider.clone(),
                model: self.args.model.clone(),
            }),
            view,
            id: self.who.id.clone(),
            max_children: self.config.spawn.max_children,
            max_context_tokens: self.config.history.max_context_tokens,
            permissions: self.state.permissions.clone(),
            registry_dir: self.who.registry_dir.clone(),
            auto_approve: self.state.auto_approve.clone(),
            reuse_after_cancel: self.reuse_after_cancel,
            show_tool_calls: self.config.ui.show_tool_results,
            theme: self.state.theme,
            log,
            notices,
            approvals,
        }
    }
}

/// Resolve the persona and let it, and the way of starting, act on the settings.
fn persona_at_start(
    config: &mut Config,
    args: &RunArgs,
    agents_dir: &Path,
    project_persona_path: Option<&Path>,
) -> Result<Persona> {
    let resolution: PersonaResolution = persona::resolve(
        args.persona.as_deref(),
        &config.runtime.persona_file,
        agents_dir,
        args.name.as_deref(),
        project_persona_path,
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
    Ok(resolution.persona)
}

/// The tools of the agent in this process, and the names `/tools` lists.
async fn connect_tools(
    config: &Config,
    persona: &Persona,
    two_level: bool,
    shutdown_rx: watch::Receiver<bool>,
) -> (ToolRegistry, Vec<String>) {
    let allowed = persona.frontmatter.allowed_tools.as_deref();
    let denied = persona.frontmatter.denied_tools.as_deref();
    let mut tools = ToolRegistry::build(config, allowed, denied);
    // Connect declared MCP servers and register their tools (fail-soft: a bad
    // server is logged and skipped, never aborting startup).
    // With sub-agents each connects its own, and nobody would use these.
    if !two_level {
        let mcp_tools = connect_mcp(config, shutdown_rx).await;
        tools.attach(mcp_tools, allowed, denied);
    }
    let mut tool_names = tools.names();
    if two_level {
        // Sub-agents do not get it.
        tool_names.retain(|name| name != "spawn");
    }
    (tools, tool_names)
}

/// Mouse-wheel scrollback. The transcript is recorded only for the
/// interactive REPL, so every other path keeps no buffer at all. While it is
/// live the input loop owns mouse reporting for the whole session, and the
/// indicator must not switch it off at the end of a turn.
fn scroll_wanted(config: &Config) -> bool {
    use std::io::IsTerminal;
    config.ui.mouse_scroll
        && config.ui.scrollback_lines > 0
        && stdin_is_tty()
        && std::io::stderr().is_terminal()
}

/// Progress indicator for the running turn. Shared with the input loop so it
/// can clear the block before writing at the bottom of the screen itself.
/// Only ever drawn on an interactive terminal.
fn progress_indicator(
    config: &Config,
    enabled: bool,
    scroll_enabled: bool,
    theme: Theme,
) -> Arc<std::sync::Mutex<StatusIndicator>> {
    Arc::new(std::sync::Mutex::new(if enabled {
        let mut ind = StatusIndicator::new(Box::new(std::io::stderr()), true, stdin_is_tty());
        ind.thinking_view = config.ui.show_thinking_mode() != ShowThinkingMode::Hidden;
        ind.theme = theme;
        ind.owns_mouse = !scroll_enabled;
        ind
    } else {
        StatusIndicator::disabled()
    }))
}

/// The Team as the agent task. It emits no events, but the display task's end is
/// what tells the input loop that nobody takes its prompts any more.
async fn run_team(
    team: Team,
    input_rx: mpsc::Receiver<AgentInput>,
    _event_tx: mpsc::Sender<AgentEvent>,
) -> Result<()> {
    team.run(input_rx).await;
    Ok(())
}

/// A started session: its tasks, and what has to outlive them.
struct Running {
    two_level: bool,
    socket: PathBuf,
    ipc_server: IpcServer,
    registry_handle: Arc<RegistryHandle>,
    input_tx: mpsc::Sender<AgentInput>,
    /// The senders with an underscore are held so that their channels do not
    /// close before the session has ended: a closed one would wake its receivers.
    _shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    _turn_in_flight_tx: watch::Sender<bool>,
    _approval_tx: Option<mpsc::Sender<ApprovalRequest>>,
    agent_handle: tokio::task::JoinHandle<Result<()>>,
    signal_task: tokio::task::JoinHandle<()>,
    ipc_task: tokio::task::JoinHandle<()>,
    stdin_task: tokio::task::JoinHandle<()>,
    display_task: tokio::task::JoinHandle<()>,
    logo_task: Option<tokio::task::JoinHandle<()>>,
}

impl Running {
    /// End the tasks in the order in which they depend on each other.
    async fn end(mut self) {
        // Shutdown begins. Like the headless path in `runners.rs`, the server must
        // reject further prompts instead of acking them into a queue that is about
        // to be destroyed: an acked message is gone without a reply or a log
        // otherwise, and its sender waits out its whole ask bound for an answer
        // that can never come.
        self.ipc_server.stopping().store(true, Ordering::SeqCst);

        // Stop input routes
        if self.two_level {
            // The loop ends on the same signal. Left to finish, it puts the screen
            // in order and prints the answers that wait there.
            let _ = tokio::time::timeout(LOOP_END_LIMIT, &mut self.stdin_task).await;
        }
        if !self.stdin_task.is_finished() {
            self.stdin_task.abort();
            let _ = self.stdin_task.await;
        }
        self.ipc_task.abort();
        let _ = self.ipc_task.await;
        self.signal_task.abort();
        let _ = self.signal_task.await;

        // Release remaining input senders -> input_rx returns None, agent loop exits
        drop(self.input_tx);

        // Wait for the agent task to finish. In case of an in-flight Provider stream,
        // set a short timeout and abort if exceeded (target under 1 second). The
        // Team first sees to it that no sub-agent is left, with limits of its own.
        let agent_abort = self.agent_handle.abort_handle();
        let limit = if self.two_level {
            CLOSE_AT_MOST
        } else {
            AGENT_END_LIMIT
        };
        let abort_timer = tokio::spawn(async move {
            tokio::time::sleep(limit).await;
            agent_abort.abort();
        });
        let _ = self.agent_handle.await;
        abort_timer.abort();
        let _ = abort_timer.await;
        // Whoever asked this process to stop takes the end of its registry entry
        // for the end of everything.
        crate::shell::commands_ended().await;
        // event_tx is dropped when the agent closure ends, causing display_task to exit
        let _ = self.display_task.await;
        // The logo's animation is bounded by its own frames; the session ending
        // does not wait for it.
        if let Some(task) = self.logo_task {
            task.abort();
            let _ = task.await;
        }

        // IPC server and registry handle are auto-cleaned on Drop, but explicit cleanup
        // is harmless and ensures thoroughness.
        drop(self.ipc_server);
        self.registry_handle.cleanup();
        IpcServer::cleanup(&self.socket);
    }
}

/// How long the agent of this process may take to end when the session does.
const AGENT_END_LIMIT: Duration = Duration::from_millis(500);

/// How long the input loop may take to end by itself when the session does: a
/// little more than the limits at its own end add up to.
const LOOP_END_LIMIT: Duration = Duration::from_secs(2);

#[cfg(test)]
mod tests;
