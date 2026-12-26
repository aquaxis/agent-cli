use super::sub_agent::{follow_main, MainLink};
use super::*;
use crate::agent::ITERATION_LIMIT_REACHED;
use crate::ipc::link::ToMain;
use tokio::signal::unix::SignalKind;

/// Headless run: register and serve peer prompts over IPC with no interactive
/// REPL. This is the target a detached `spawn` launches (`Command::Serve`); it
/// may also be run directly for a foreground headless agent.
///
/// It builds the same provider / IPC server / registry / agent / display stack
/// as [`run`], but omits the stdin input loop entirely — a detached process has
/// `stdin` pointed at `/dev/null`, and [`run`] treats stdin EOF as shutdown,
/// which would kill the agent immediately. With no console to answer tool
/// approval, serve mode forces `auto_approve = true` and builds the agent with
/// `approval_tx: None`, so it never blocks on a y/N prompt. Shutdown converges
/// on `SIGINT` / `SIGTERM` / `SIGHUP` (via the signal task) or an `IpcMessage::Shutdown`.
pub async fn run_headless(config: Config, source: ConfigSource, args: RunArgs) -> Result<()> {
    serve(config, source, args, None).await
}

/// [`run_headless`], or with `main` the sub-agent of an interactive agent-cli.
/// That one takes its prompts from `main` alone, asks it about its tool calls
/// and creates no agents. It fails only as long as it has not said `Hello`.
pub(super) async fn serve(
    mut config: Config,
    source: ConfigSource,
    args: RunArgs,
    main: Option<MainLink>,
) -> Result<()> {
    let is_sub_agent = main.is_some();
    config.apply_overrides(args.provider.as_deref(), args.model.as_deref());
    if is_sub_agent {
        config.tools.enabled.retain(|tool| tool != "spawn");
    }
    let persona = headless_persona(&mut config, &args, is_sub_agent)?;
    let provider = ai::build(&mut config, &source)?;
    let model = provider.model().to_string();

    let who = Identity::new(&config, &args)?;
    // SIGINT / SIGTERM / SIGHUP handler. Before the socket: from there on there is
    // something to clean up.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let signal_task = shut_down_on_signal(shutdown_tx.clone());
    let mut ipc_server = bind_headless(&who, is_sub_agent).await?;
    let ipc_rx = ipc_server
        .take_rx()
        .expect("IpcServer rx should be available immediately after bind");
    // Raised when the shutdown begins; the IPC server answers new prompts
    // itself instead of acking them into a queue that would be destroyed. Also
    // the Agent's skip condition for its queued prompts (only a genuinely
    // stopping session refuses its queue).
    let stopping = ipc_server.stopping();
    let registry_handle = Arc::new(who.register(&config, &model, &persona).await?);

    let log = ConversationLog::open(&config.log_dir()?, &who.id).await?;

    let (input_tx, input_rx) = mpsc::channel::<AgentInput>(32);

    // Headless: no console, so no user input can raise this token — only the
    // main agent of a sub-agent, and the shutdown path, so the in-flight turn
    // closes cleanly (`finish_cancelled` instead of being dropped mid-stream).
    let cancel = Arc::new(CancelToken::default());

    // From here on the main agent is listened to, so its end is noticed even
    // while a slow MCP server is being connected.
    let mut approval_tx = None;
    let mut to_main = None;
    let mut link_task = None;
    if let Some(link) = main {
        let _ = link.tx.send(ToMain::Hello {
            protocol: crate::ipc::link::PROTOCOL,
            id: who.id.clone(),
            pid: std::process::id(),
            model: model.clone(),
        });
        let (tx, approval_rx) = mpsc::channel::<ApprovalRequest>(8);
        approval_tx = Some(tx);
        to_main = Some(link.tx.clone());
        link_task = Some(tokio::spawn(follow_main(
            link,
            input_tx.clone(),
            approval_rx,
            cancel.clone(),
            shutdown_tx.clone(),
        )));
    }

    // The forwarder and a sub-agent's link task own the only senders: the input
    // channel closes when they end (aborted at teardown), which is what lets
    // the agent loop drain and end on the closed channel. It runs from here on
    // because another agent may ask this one to stop while it connects.
    let ipc_task = tokio::spawn(forward_ipc(
        ipc_rx,
        input_tx,
        shutdown_tx.clone(),
        shutdown_rx.clone(),
        || {},
    ));

    let tools = headless_tools(&config, &persona, shutdown_rx.clone()).await;
    let stopped_early = *shutdown_rx.borrow();
    if stopped_early {
        // The agent gets to see the prompts that came meanwhile, only to refuse
        // them.
        stopping.store(true, Ordering::SeqCst);
        cancel.cancel_own(usize::MAX);
    }
    let history = Agent::build_initial_history(&persona);
    let permissions = headless_permissions(&config);
    // A sub-agent waits for its next prompt as long as its main agent is there.
    let exit_when_idle = args.exit_when_idle && !is_sub_agent;

    let agent = Agent {
        id: who.id.clone(),
        group: who.group.clone(),
        persona,
        provider,
        tools,
        config: config.clone(),
        config_source: source,
        registry_dir: who.registry_dir.clone(),
        ancestors: who.ancestors.clone(),
        log: Some(log),
        // A headless agent has no console to answer tool-approval prompts, so it
        // must auto-approve and never request confirmation (approval_tx: None).
        // `[permissions] deny` is therefore the *only* thing that can stop a tool
        // call here, which is precisely why a deny outranks auto-approval.
        // A sub-agent is the opposite case: it asks, whatever is configured.
        auto_approve: Arc::new(AtomicBool::new(!is_sub_agent)),
        permissions,
        cancel: cancel.clone(),
        stopping: stopping.clone(),
        // A headless agent launched with the `--exit-when-idle` flag ends
        // its loop when its work is done (the input channel is empty after
        // the last processed input); `wait_for_end` below fires the
        // normal teardown on the agent task's end.
        exit_when_idle,
        approval_tx,
        to_main,
        history,
        outcome: crate::ipc::TurnOutcome::Answered,
        cut_off: Vec::new(),
    };

    let (event_tx, event_rx) = mpsc::channel::<AgentEvent>(64);
    if !stopped_early {
        announce(&who, &config, &model);
    }
    let mut agent_handle = tokio::spawn(agent.run(input_rx, event_tx));

    let display_task = tokio::spawn(display_headless(
        event_rx,
        config.ui.show_thinking_mode(),
        config.ui.show_tool_results,
    ));

    let ends_with_agent = exit_when_idle || is_sub_agent;
    let agent_finished = wait_for_end(
        shutdown_rx,
        &shutdown_tx,
        &mut agent_handle,
        ends_with_agent,
    )
    .await;

    // Shutdown begins: reject further prompts (the server answers them with
    // the stopping error), finish the current turn cleanly, skip queued
    // prompts with a truthful reply, and only then tear down.
    stopping.store(true, Ordering::SeqCst);

    ipc_task.abort();
    let _ = ipc_task.await;
    signal_task.abort();
    let _ = signal_task.await;

    // The aborted forwarder dropped the last sender. Cancel the current turn
    // so it closes with `finish_cancelled` instead of being dropped
    // mid-stream, and let the agent loop skip the remaining queue with
    // truthful replies before ending on the closed channel.
    cancel.cancel();
    // A prompt a sub-agent was given but has not begun is covered only by this.
    cancel.cancel_own(usize::MAX);
    if let Some(task) = link_task {
        task.abort();
        let _ = task.await;
    }
    if !agent_finished {
        drain_agent(agent_handle).await;
    }
    let _ = display_task.await;

    drop(ipc_server);
    registry_handle.cleanup();
    IpcServer::cleanup(&who.socket);
    Ok(())
}

/// Resolve the persona and let it, and the way of starting, act on the settings.
fn headless_persona(config: &mut Config, args: &RunArgs, is_sub_agent: bool) -> Result<Persona> {
    let agents_dir = config.agents_dir()?;
    // A headless agent reads the directory it was started in exactly as an
    // interactive one does — a detached child inherits that directory.
    let project_persona_path = config::local_persona_candidate();
    let resolution: PersonaResolution = persona::resolve(
        args.persona.as_deref(),
        &config.runtime.persona_file,
        &agents_dir,
        // A sub-agent's name is generated; a persona file that happens to be
        // called the same is not meant for it.
        args.name.as_deref().filter(|_| !is_sub_agent),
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

    config.start = config::Start::new(is_sub_agent, &resolution.persona);
    config.apply_persona_overrides(
        resolution.persona.frontmatter.model.as_deref(),
        resolution.persona.frontmatter.temperature,
    );
    Ok(resolution.persona)
}

async fn bind_headless(who: &Identity, is_sub_agent: bool) -> Result<IpcServer> {
    if !is_sub_agent {
        return IpcServer::bind(who.socket.clone()).await;
    }
    // A prompt from elsewhere would keep it busy, and would enter its
    // conversation, without the main agent knowing.
    let refusal = match who.ancestors.last() {
        Some(main) => format!("this agent works for {main}; send to that agent"),
        None => "this agent works for another one; send to that agent".to_string(),
    };
    IpcServer::bind_refusing(who.socket.clone(), refusal).await
}

/// The agent's tools, without those of the MCP servers if the shutdown comes
/// before all of them are connected.
async fn headless_tools(
    config: &Config,
    persona: &Persona,
    shutdown_rx: watch::Receiver<bool>,
) -> ToolRegistry {
    let allowed = persona.frontmatter.allowed_tools.as_deref();
    let denied = persona.frontmatter.denied_tools.as_deref();
    let mut tools = ToolRegistry::build(config, allowed, denied);
    let mcp_tools = connect_mcp(config, shutdown_rx).await;
    tools.attach(mcp_tools, allowed, denied);
    tools
}

fn headless_permissions(config: &Config) -> Arc<crate::permissions::Ruleset> {
    let permissions = crate::permissions::Ruleset::from_config(&config.permissions);
    for warning in permissions.warnings() {
        tracing::warn!(target: "permissions", "{warning}");
    }
    Arc::new(permissions)
}

fn announce(who: &Identity, config: &Config, model: &str) {
    // Serve mode never colours: `Theme::plain()` makes this the same bytes as
    // before, and keeps every headless consumer's parsing intact.
    let line = format!(
        "agent-cli serving headless: id={} name={} provider={} model={model}",
        who.id.as_str(),
        who.name.as_deref().unwrap_or("-"),
        config.provider.kind,
    );
    println!("{}", Theme::plain().out(Role::Banner, &line));
    let _ = std::io::stdout().flush();
}

async fn display_headless(
    mut event_rx: mpsc::Receiver<AgentEvent>,
    show_thinking: ShowThinkingMode,
    show_tool_results: bool,
) {
    let mut display_state = DisplayState::new(stdin_is_tty());
    display_state.show_tool_results = show_tool_results;
    while let Some(ev) = event_rx.recv().await {
        display_event(ev, show_thinking, &mut display_state);
    }
}

type AgentTask = tokio::task::JoinHandle<Result<()>>;

/// Block until a shutdown notification arrives (signal or IPC Shutdown) —
/// or, with `--exit-when-idle`, until the agent's own loop ends: the
/// agent breaks out of its input loop when the work is done and the input
/// channel has gone quiet, and that quiet end raises the same shutdown
/// watch here, so the teardown behind it is exactly the normal one. A sub-agent
/// whose agent task has died must not stay either: its main agent would wait
/// for an answer that cannot come.
///
/// Returns whether the agent task's result has been consumed: a finished
/// `JoinHandle` must not be polled again.
async fn wait_for_end(
    mut shutdown_rx: watch::Receiver<bool>,
    shutdown_tx: &watch::Sender<bool>,
    agent_handle: &mut AgentTask,
    ends_with_agent: bool,
) -> bool {
    loop {
        if *shutdown_rx.borrow() {
            return false;
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return false;
                }
            }
            // The agent's loop ended on its own (quiet exit). Distinguish
            // it from an aborted task by waiting for the handle's result.
            res = &mut *agent_handle, if ends_with_agent => {
                if let Err(e) = res {
                    tracing::warn!(error = %e, "agent task ended with an error (quiet exit)");
                }
                let _ = shutdown_tx.send(true);
                return true;
            }
        }
    }
}

/// Wait for the agent task within the drain window. A `JoinHandle` that has
/// yielded its result panics if polled again ("JoinHandle polled after
/// completion"), so it is awaited again only after an abort, never after it has
/// finished.
async fn drain_agent(mut agent_handle: AgentTask) {
    let drained = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, &mut agent_handle).await;
    if drained.is_err() {
        // did not finish in time: abort the task and reap it
        agent_handle.abort();
        let _ = agent_handle.await;
    }
}

/// The one-shot mode: one prompt in, the answer out, the session ends. `run -p
/// "<prompt>"` (the `Command::OneShot` arm) lands here. The assembly mirrors
/// `run_headless`'s — persona, provider, tools, MCP, the conversation log and
/// the registry entry are the same one identity the REPL would build — but
/// nothing listens: no IPC server is bound, no REPL input loop runs, and the
/// process exits as soon as the one turn completes. The answer streams to
/// stdout as the model produces it (the `Text` deltas, plain), and nothing else
/// prints (the one-shot's output stays pipe-friendly: the answer alone, errors
/// to stderr). Without a complete answer it exits non-zero: 1 after an error and
/// at the iteration limit, 128 + the signal's number after SIGINT, SIGTERM and SIGHUP.
pub async fn run_oneshot(
    mut config: Config,
    source: ConfigSource,
    args: RunArgs,
    prompt: String,
) -> Result<()> {
    config.apply_overrides(args.provider.as_deref(), args.model.as_deref());

    let id = AgentId::new();
    let name = args.name.clone();
    let agents_dir = config.agents_dir()?;
    let project_persona_path = config::local_persona_candidate();
    let resolution: PersonaResolution = persona::resolve(
        args.persona.as_deref(),
        &config.runtime.persona_file,
        &agents_dir,
        name.as_deref(),
        project_persona_path.as_deref(),
    )?;

    config.start = config::Start::new(false, &resolution.persona);
    config.apply_persona_overrides(
        resolution.persona.frontmatter.model.as_deref(),
        resolution.persona.frontmatter.temperature,
    );

    let provider = ai::build(&mut config, &source)?;

    // The one-shot is a session: it registers like any other identity until the
    // one turn is over, shares the same ancestors rules, and keeps the
    // conversation log (the one turn's record).
    let registry_dir = config.registry_dir()?;
    let entry = RegistryEntry {
        id: id.clone(),
        name: name.clone(),
        group: config.resolve_group(args.group.as_deref()),
        pid: std::process::id(),
        started_at: Utc::now(),
        provider: config.provider.kind.clone(),
        model: provider.model().to_string(),
        // No socket is bound: nothing can prompt the process over IPC, and
        // whoever reads the registry does not list it.
        socket: PathBuf::new(),
        persona: Some(resolution.persona.summary()),
        ancestors: crate::ipc::registry::ancestors_from_env(),
        turn: None,
    };
    let mut termination = Termination::listen();
    let registry_handle = RegistryHandle::register(&registry_dir, &entry).await?;

    let log = ConversationLog::open(&config.log_dir()?, &id).await?;

    let allowed = resolution.persona.frontmatter.allowed_tools.clone();
    let denied = resolution.persona.frontmatter.denied_tools.clone();
    let mut tools = ToolRegistry::build(&config, allowed.as_deref(), denied.as_deref());
    let mcp_tools = tokio::select! {
        biased;
        signal = termination.received() => exit_on_signal(signal, &registry_handle),
        tools = crate::mcp::connect_all(&config.mcp) => tools,
    };
    tools.attach(mcp_tools, allowed.as_deref(), denied.as_deref());

    let history = Agent::build_initial_history(&resolution.persona);
    // No console answers an approval mid-shot: the headless rule applies.
    let auto_approve = Arc::new(AtomicBool::new(true));
    let permissions = headless_permissions(&config);
    let cancel = Arc::new(CancelToken::default());

    let agent = Agent {
        id: id.clone(),
        group: entry.group.clone(),
        persona: resolution.persona,
        provider,
        tools,
        config: config.clone(),
        config_source: source.clone(),
        registry_dir: registry_dir.clone(),
        ancestors: entry.ancestors.clone(),
        log: Some(log),
        auto_approve,
        permissions,
        cancel: cancel.clone(),
        stopping: Arc::new(AtomicBool::new(false)),
        exit_when_idle: true,
        approval_tx: None,
        to_main: None,
        history,
        outcome: crate::ipc::TurnOutcome::Answered,
        cut_off: Vec::new(),
    };

    let (input_tx, input_rx) = mpsc::channel::<AgentInput>(8);
    let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(64);

    let mut agent_handle = tokio::spawn(async move { agent.run(input_rx, event_tx).await });

    // The one prompt, then the input channel closes: the agent processes it
    // and its loop ends (exit_when_idle), the task finishes, the answer has
    // streamed through the events below.
    if input_tx.send(AgentInput::UserPrompt(prompt)).await.is_err() {
        return Err(crate::error::AppError::Other(
            "the agent task ended before the prompt was accepted".into(),
        ));
    }
    drop(input_tx);

    let mut turn_text = String::new();
    let mut turn_errored: Option<String> = None;
    let mut limit_reached = false;
    loop {
        let ev = tokio::select! {
            biased;
            signal = termination.received() => {
                end_turn(&registry_handle, &cancel, event_rx, agent_handle).await;
                if !turn_text.is_empty() && !turn_text.ends_with('\n') {
                    let _ = print_answer("\n");
                }
                exit_on_signal(signal, &registry_handle);
            }
            ev = event_rx.recv() => ev,
        };
        let Some(ev) = ev else { break };
        match ev {
            AgentEvent::Text { delta } => {
                if let Err(e) = print_answer(&delta) {
                    end_turn(&registry_handle, &cancel, event_rx, agent_handle).await;
                    exit_unread(&e, &registry_handle);
                }
                turn_text.push_str(&delta);
            }
            AgentEvent::Error { message } => {
                turn_errored = Some(message);
            }
            AgentEvent::CutOff { message } => print_notice(&format!("warning: {message}")),
            AgentEvent::Info { message } if message == ITERATION_LIMIT_REACHED => {
                limit_reached = true;
            }
            AgentEvent::Done => break,
            _ => {}
        }
    }
    // Drain the agent task's own end.
    let turn_errored = turn_errored.or(agent_failure(&mut agent_handle).await);

    if let Some(message) = turn_errored {
        if !turn_text.is_empty() && !turn_text.ends_with('\n') {
            let _ = print_answer("\n");
        }
        print_notice(&format!("error: {message}"));
        registry_handle.cleanup();
        crate::shell::exit(1);
    }
    if !turn_text.ends_with('\n') {
        if let Err(e) = print_answer("\n") {
            exit_unread(&e, &registry_handle);
        }
    }
    registry_handle.cleanup();
    if limit_reached {
        print_notice(&format!(
            "error: {ITERATION_LIMIT_REACHED}; the answer is incomplete \
             ([runtime] max_tool_iterations = {})",
            config.runtime.max_tool_iterations.max(1)
        ));
        crate::shell::exit(1);
    }
    Ok(())
}

/// Wait for the agent of a one-shot whose turn is over. Returns what went wrong
/// if the task did not end by itself: a panic closes the event channel, which
/// looks like the end of the turn.
async fn agent_failure(agent_handle: &mut AgentTask) -> Option<String> {
    match tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, agent_handle).await {
        Ok(Ok(Err(e))) => Some(e.to_string()),
        Ok(Err(e)) => Some(format!("the agent task failed: {e}")),
        Ok(Ok(Ok(()))) | Err(_) => None,
    }
}

/// End the turn of a one-shot before it is complete.
async fn end_turn(
    registry_handle: &RegistryHandle,
    cancel: &CancelToken,
    event_rx: mpsc::Receiver<AgentEvent>,
    agent_handle: AgentTask,
) {
    // Before the wait: an agent-cli that runs this one as a command kills it
    // 0.3 s after SIGTERM.
    registry_handle.cleanup();
    cancel.cancel_own(usize::MAX);
    // Nobody reads what the agent still says, and it does not wait for that.
    drop(event_rx);
    end_agent(agent_handle).await;
}

/// Wait for the cancelled agent of a one-shot, which ends the programs it
/// started. A tool that never yields cannot be aborted either, and is not
/// waited for.
async fn end_agent(mut agent_handle: AgentTask) {
    let ended = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, &mut agent_handle).await;
    if ended.is_err() {
        agent_handle.abort();
        let _ = tokio::time::timeout(Duration::from_secs(1), agent_handle).await;
    }
}

/// The end of a one-shot that has no complete answer because of a signal, with
/// the exit code a shell gives for it.
fn exit_on_signal(signal: SignalKind, registry_handle: &RegistryHandle) -> ! {
    registry_handle.cleanup();
    let name = if signal == SignalKind::interrupt() {
        "SIGINT"
    } else if signal == SignalKind::hangup() {
        "SIGHUP"
    } else {
        "SIGTERM"
    };
    print_notice(&format!(
        "error: stopped by {name} before the answer was complete"
    ));
    crate::shell::exit(128 + signal.as_raw_value());
}

/// The end of a one-shot whose answer cannot be written. If nobody reads it any
/// more (`| head -1`), it ends without a message, with the exit code a shell
/// gives for SIGPIPE.
fn exit_unread(error: &std::io::Error, registry_handle: &RegistryHandle) -> ! {
    registry_handle.cleanup();
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        crate::shell::exit(128 + libc::SIGPIPE);
    }
    print_notice(&format!("error: cannot write the answer: {error}"));
    crate::shell::exit(1);
}

/// `print!` would panic where nobody reads stdout any more.
fn print_answer(text: &str) -> std::io::Result<()> {
    let mut stdout = std::io::stdout();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()
}

/// `eprintln!` for a stderr that may be closed as well.
fn print_notice(text: &str) {
    let _ = writeln!(std::io::stderr(), "{text}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_agent_task_that_panics_is_a_failure() {
        let mut panics: AgentTask = tokio::spawn(async { panic!("on purpose") });
        let failure = agent_failure(&mut panics).await.unwrap();
        assert!(failure.contains("panicked"), "{failure}");
        let mut ends: AgentTask = tokio::spawn(async { Ok(()) });
        assert_eq!(agent_failure(&mut ends).await, None);
    }
}
