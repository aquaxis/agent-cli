//! What an interactive start and a headless one have in common: how the process
//! is known to the other agents, and the way in for their messages.

use tokio::signal::unix::{signal, Signal, SignalKind};

use super::*;

/// How the other agents see this process, and where they reach it.
pub(super) struct Identity {
    pub(super) id: AgentId,
    pub(super) name: Option<String>,
    pub(super) group: Option<crate::id::GroupId>,
    /// The chain of agents that created this one, set by the launcher on this
    /// process' environment. Empty means a human started it: depth 0, and this
    /// agent is the root of its own tree.
    pub(super) ancestors: Vec<AgentId>,
    pub(super) registry_dir: PathBuf,
    pub(super) socket: PathBuf,
}

impl Identity {
    /// A new one, for the process that starts with `args`.
    pub(super) fn new(config: &Config, args: &RunArgs) -> Result<Self> {
        let id = AgentId::new();
        let registry_dir = config.registry_dir()?;
        Ok(Self {
            name: args.name.clone(),
            group: config.resolve_group(args.group.as_deref()),
            ancestors: crate::ipc::registry::ancestors_from_env(),
            socket: registry_dir.join(format!("{}.sock", id.as_str())),
            registry_dir,
            id,
        })
    }

    /// Enter it into the registry, until the handle is cleaned up or dropped.
    pub(super) async fn register(
        &self,
        config: &Config,
        model: &str,
        persona: &Persona,
    ) -> Result<RegistryHandle> {
        let entry = RegistryEntry {
            id: self.id.clone(),
            name: self.name.clone(),
            group: self.group.clone(),
            pid: std::process::id(),
            started_at: Utc::now(),
            provider: config.provider.kind.clone(),
            model: model.to_string(),
            socket: self.socket.clone(),
            persona: Some(persona.summary()),
            ancestors: self.ancestors.clone(),
            turn: None,
        };
        RegistryHandle::register(&self.registry_dir, &entry).await
    }

    /// Open the socket and enter the process into the registry. With a `refusal`
    /// the socket answers every prompt with that.
    ///
    /// The signals are heard before the socket is there: from then on there is
    /// something to clean up.
    pub(super) async fn become_reachable(
        &self,
        config: &Config,
        model: &str,
        persona: &Persona,
        refusal: Option<String>,
    ) -> Result<Reachable> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let signal_task = shut_down_on_signal(shutdown_tx.clone());
        let mut ipc_server = match refusal {
            None => IpcServer::bind(self.socket.clone()).await?,
            Some(refusal) => IpcServer::bind_refusing(self.socket.clone(), refusal).await?,
        };
        let ipc_rx = ipc_server
            .take_rx()
            .expect("IpcServer rx should be available immediately after bind");
        let registry_handle = Arc::new(self.register(config, model, persona).await?);
        Ok(Reachable {
            shutdown_tx,
            shutdown_rx,
            signal_task,
            ipc_server,
            ipc_rx,
            registry_handle,
        })
    }
}

/// What a process holds once the other agents can reach it. Taken apart in this
/// order, it is dropped from the bottom to the top if the start fails later.
pub(super) struct Reachable {
    pub(super) shutdown_tx: watch::Sender<bool>,
    pub(super) shutdown_rx: watch::Receiver<bool>,
    pub(super) signal_task: tokio::task::JoinHandle<()>,
    pub(super) ipc_server: IpcServer,
    pub(super) ipc_rx: mpsc::Receiver<IpcMessage>,
    pub(super) registry_handle: Arc<RegistryHandle>,
}

/// Abort a task and wait until it is gone, with all that it held.
pub(super) async fn abort_and_wait<T>(task: tokio::task::JoinHandle<T>) {
    task.abort();
    let _ = task.await;
}

/// Log it if the persona is the builtin one or the project's own.
pub(super) fn log_persona_source(resolution: &PersonaResolution) {
    if resolution.builtin_used {
        tracing::info!("using builtin default persona");
    }
    if resolution.project_used {
        if let Some(p) = &resolution.persona.source_path {
            tracing::info!("using project persona {}", p.display());
        }
    }
}

/// Let the persona, and the way of starting, act on the settings.
pub(super) fn configure_start(config: &mut Config, at_prompt: bool, persona: &Persona) {
    config.start = config::Start::new(at_prompt, persona);
    // Reflect persona-derived model / temperature into Provider settings
    config.apply_persona_overrides(
        persona.frontmatter.model.as_deref(),
        persona.frontmatter.temperature,
    );
}

/// The agent's tools, without those of the MCP servers if the shutdown comes
/// before all of them are connected.
pub(super) async fn tools_with_mcp(
    config: &Config,
    persona: &Persona,
    shutdown_rx: watch::Receiver<bool>,
) -> ToolRegistry {
    let allowed = persona.frontmatter.allowed_tools.as_deref();
    let denied = persona.frontmatter.denied_tools.as_deref();
    let mut tools = ToolRegistry::build(config, allowed, denied);
    // Connect declared MCP servers and register their tools (fail-soft: a bad
    // server is logged and skipped, never aborting startup).
    let mcp_tools = connect_mcp(config, shutdown_rx).await;
    tools.attach(mcp_tools, allowed, denied);
    tools
}

/// SIGINT, SIGTERM and SIGHUP. None ends the process by itself any more once this is
/// made, so it comes before anything that would be left behind.
pub(crate) struct Termination {
    interrupt: Option<Signal>,
    terminate: Option<Signal>,
    /// `None` also where it is ignored, as under `nohup`: it stays so.
    hangup: Option<Signal>,
}

impl Termination {
    pub(crate) fn listen() -> Self {
        let listen = |kind: SignalKind, name: &str| {
            signal(kind)
                .inspect_err(|e| tracing::warn!(error = %e, "failed to install {name} handler"))
                .ok()
        };
        Self {
            interrupt: listen(SignalKind::interrupt(), "SIGINT"),
            terminate: listen(SignalKind::terminate(), "SIGTERM"),
            hangup: if hangup_ignored() {
                None
            } else {
                listen(SignalKind::hangup(), "SIGHUP")
            },
        }
    }

    /// Wait for one of them. Dropping this future loses nothing.
    pub(crate) async fn received(&mut self) -> SignalKind {
        async fn next(signal: &mut Option<Signal>) {
            let came = match signal {
                Some(signal) => signal.recv().await,
                None => None,
            };
            if came.is_none() {
                std::future::pending::<()>().await;
            }
        }
        tokio::select! {
            _ = next(&mut self.interrupt) => SignalKind::interrupt(),
            _ = next(&mut self.terminate) => SignalKind::terminate(),
            _ = next(&mut self.hangup) => SignalKind::hangup(),
        }
    }
}

fn hangup_ignored() -> bool {
    // Safety: sigaction(2) without a new action only reports the present one.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut action) == 0
            && action.sa_sigaction == libc::SIG_IGN
    }
}

/// Begin the shutdown on a signal, from this call on.
pub(super) fn shut_down_on_signal(shutdown_tx: watch::Sender<bool>) -> tokio::task::JoinHandle<()> {
    let mut termination = Termination::listen();
    tokio::spawn(async move {
        termination.received().await;
        tracing::debug!("termination signal received, broadcasting shutdown");
        let _ = shutdown_tx.send(true);
    })
}

/// The tools of the MCP servers, or none if the shutdown comes before all of
/// them are connected. The servers started until then end with this future.
pub(super) async fn connect_mcp(
    config: &Config,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Vec<Arc<dyn crate::tools::Tool>> {
    tokio::select! {
        biased;
        _ = shutdown_rx.wait_for(|down| *down) => Vec::new(),
        tools = crate::mcp::connect_all(&config.mcp) => tools,
    }
}

/// Forward IPC messages to the agent until the shutdown, which a peer's message
/// can also ask for. `on_prompt` is called for each prompt before it is handed
/// over.
pub(super) async fn forward_ipc(
    mut ipc_rx: mpsc::Receiver<IpcMessage>,
    input_tx: mpsc::Sender<AgentInput>,
    shutdown_tx: watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
    on_prompt: impl Fn(),
) {
    loop {
        let message = tokio::select! {
            res = ipc_rx.recv() => res,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
        };
        let input = match message {
            Some(IpcMessage::Prompt {
                from,
                from_name,
                text,
                reply_to,
            }) => {
                on_prompt();
                AgentInput::PeerPrompt {
                    from,
                    from_name,
                    text,
                    reply_to,
                }
            }
            // A peer reporting a result: added to the
            // conversation, no turn run, no answer produced.
            Some(IpcMessage::Context {
                from,
                from_name,
                text,
            }) => AgentInput::Context {
                text: crate::agent::peer_context_text(&from, from_name.as_deref(), &text),
                source: crate::agent::ContextSource::Peer { from, from_name },
            },
            // A peer requested we shut down (e.g. `agent-cli stop` / `/stop`).
            Some(IpcMessage::Shutdown) => {
                let _ = shutdown_tx.send(true);
                break;
            }
            Some(_) => continue,
            None => break,
        };
        if input_tx.send(input).await.is_err() {
            break;
        }
    }
}
