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
}

/// SIGINT, SIGTERM and SIGHUP. None ends the process by itself any more once this is
/// made, so it comes before anything that would be left behind.
pub(super) struct Termination {
    interrupt: Option<Signal>,
    terminate: Option<Signal>,
    /// `None` also where it is ignored, as under `nohup`: it stays so.
    hangup: Option<Signal>,
}

impl Termination {
    pub(super) fn listen() -> Self {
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
    pub(super) async fn received(&mut self) -> SignalKind {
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
