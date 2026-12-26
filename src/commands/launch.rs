//! Starting other agent-cli processes: detached peers and sub-agents.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::cli::RunArgs;
use crate::config::{Config, ConfigSource};
use crate::error::{AppError, Result};
use crate::id::AgentId;
use crate::ipc::link::{self, Link, ToMain, ToSub};
use crate::ipc::registry::{self, RegistryEntry};

/// Launch a detached, headless agent-cli process that does not depend on this
/// one. Prints the child's registry identity and returns; the child keeps
/// running in its own session.
pub async fn spawn(cfg: &Config, source: &ConfigSource, args: RunArgs) -> Result<()> {
    // A human started this one, so it is the root of its own tree.
    let entry = spawn_detached(source.chain(), &cfg.registry_dir()?, &args, &[]).await?;
    println!(
        "spawned detached agent: id={} name={} pid={} socket={}",
        entry.id,
        entry.name.as_deref().unwrap_or("-"),
        entry.pid,
        entry.socket.display()
    );
    Ok(())
}

/// The program to start another agent with: this one.
///
/// Once the file was replaced, by `agent-cli update` for example, its path as
/// the system reports it no longer exists. The image this process runs from can
/// still be started, and is the better choice anyway: both sides then have the
/// same version. It is not the first choice because the process would be listed
/// under the name `exe`.
fn own_exe() -> Result<PathBuf> {
    let reported =
        std::env::current_exe().map_err(|e| AppError::Other(format!("current_exe: {e}")))?;
    Ok(startable(reported))
}

pub(super) fn startable(reported: PathBuf) -> PathBuf {
    if cfg!(target_os = "linux") && !reported.exists() {
        return PathBuf::from("/proc/self/exe");
    }
    reported
}

/// Start `exe --config <layer>… serve <serve_flags> <passthrough run args>`
/// detached from this process. Returns once the program runs; what becomes of
/// it is for the caller to find out.
///
/// **Every layer of the parent's config chain is passed, lowest first.** Handing
/// the child only the top layer would drop the user-level base, and with it any
/// `[permissions] deny` set machine-wide — a detached agent running under weaker
/// rules than the agent that spawned it. The paths are absolute, so the child
/// reconstructs the same configuration regardless of the working directory it
/// inherits.
///
/// It is launched with a **double fork**: the intermediate process `setsid`s and
/// `_exit`s, so the real `serve` process is reparented to init — it survives the
/// launcher's exit, `Ctrl+C`, and terminal hang-up, and it never lingers as a
/// zombie under a long-lived launcher. The price is that its pid is not known
/// here.
/// `ancestors` is the chain the new peer belongs to, root first: the creator's
/// own chain plus the creator itself. Empty means a human started this peer
/// directly, which makes it the root of its own tree.
fn launch(
    exe: &Path,
    config_chain: &[PathBuf],
    args: &RunArgs,
    ancestors: &[AgentId],
    stdin: Stdio,
    serve_flags: &[&str],
) -> Result<()> {
    let mut cmd = std::process::Command::new(exe);
    for layer in config_chain {
        cmd.arg("--config").arg(layer);
    }
    cmd.arg("serve").args(serve_flags);
    if let Some(name) = &args.name {
        cmd.arg("--name").arg(name);
    }
    if let Some(group) = &args.group {
        cmd.arg("--group").arg(group);
    }
    if let Some(provider) = &args.provider {
        cmd.arg("--provider").arg(provider);
    }
    if let Some(model) = &args.model {
        cmd.arg("--model").arg(model);
    }
    if let Some(persona) = &args.persona {
        cmd.arg("--persona").arg(persona);
    }
    if args.auto_approve_tools {
        cmd.arg("--auto-approve-tools");
    }
    // The quiet-exit flag rides the child's own argument vector — a peer
    // launched to finish its work and leave must be told so at launch.
    if args.exit_when_idle {
        cmd.arg("--exit-when-idle");
    }
    cmd.stdin(stdin).stdout(Stdio::null()).stderr(Stdio::null());
    // Lineage travels on the child's environment, not its argument vector, so
    // every existing subcommand keeps the command line — and the behaviour —
    // it has always had.
    if !ancestors.is_empty() {
        cmd.env(
            registry::ENV_ANCESTORS,
            registry::ancestors_to_env(ancestors),
        );
    }

    // Double fork so the serve process is fully detached: a new session
    // (setsid) makes it immune to the launcher's terminal signals, and being
    // reparented to init means it neither dies with the launcher nor lingers as
    // a zombie under a long-lived one. Safety: the closure runs in the forked
    // child before exec and calls only async-signal-safe primitives.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            match libc::fork() {
                -1 => return Err(std::io::Error::last_os_error()),
                0 => {}              // grandchild: fall through to setsid + exec
                _ => libc::_exit(0), // intermediate: exit so init adopts the grandchild
            }
            libc::setsid();
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| AppError::Other(format!("spawn detached agent: {e}")))?;
    // Reap the intermediate (it _exit(0)s immediately after forking the
    // grandchild), so it never becomes a zombie. The grandchild is already
    // reparented to init and is unaffected.
    let _ = child.wait();
    // `cmd` is dropped here, and with it this process's copy of the child's
    // stdin: while that is open, the end of the child cannot be seen on a link.
    Ok(())
}

/// [`launch`] a headless agent-cli process that does not depend on this one, and
/// wait (bounded) for it to self-register.
///
/// The child shares this process's `registry_dir` (it is launched with the same
/// config files), so it is immediately a discoverable peer. Because the double
/// fork hides its pid, registration is matched by the *new* registry id (and by
/// `--name` when given).
pub async fn spawn_detached(
    config_chain: &[PathBuf],
    registry_dir: &Path,
    args: &RunArgs,
    ancestors: &[AgentId],
) -> Result<RegistryEntry> {
    // Snapshot existing registry ids so we can identify the one the child adds.
    let before: std::collections::HashSet<String> = registry::list_entries(registry_dir)
        .unwrap_or_default()
        .into_iter()
        .map(|e| e.id.to_string())
        .collect();

    launch(
        &own_exe()?,
        config_chain,
        args,
        ancestors,
        Stdio::null(),
        &[],
    )?;

    // Wait (bounded) for the grandchild to self-register: a registry entry whose
    // id is new since the snapshot and whose name is the one it was given. None
    // counts too: the main agent's sub-agents, which can register at any
    // moment, all have a name.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let entries = registry::list_entries(registry_dir).unwrap_or_default();
        let found = entries
            .into_iter()
            .find(|e| !before.contains(&e.id.to_string()) && e.name == args.name);
        if let Some(e) = found {
            return Ok(e);
        }
        if std::time::Instant::now() >= deadline {
            return Err(AppError::Other(
                "detached agent did not register within 5s".to_string(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// How long a sub-agent may take from its launch to its `Hello`.
const SUB_AGENT_START_LIMIT: Duration = Duration::from_secs(10);

/// A sub-agent of the interactive start, ready for its first prompt.
///
/// The connection is what keeps it alive: it ends by itself once `to_sub` is
/// dropped or this process is gone. `from_sub` ends when the sub-agent did.
pub struct SubAgent {
    pub id: AgentId,
    pub pid: u32,
    pub model: String,
    pub to_sub: mpsc::UnboundedSender<ToSub>,
    pub from_sub: mpsc::UnboundedReceiver<ToMain>,
}

/// Start a sub-agent that works for this agent alone (`serve --sub-agent`) and
/// wait until it is ready. An error carries the reason it gave, if it had the
/// time to give one. Dropping this future gives the sub-agent up as well.
pub async fn start_sub_agent(
    config_chain: &[PathBuf],
    args: &RunArgs,
    ancestors: &[AgentId],
) -> Result<SubAgent> {
    let limit = SUB_AGENT_START_LIMIT;
    start_sub_agent_with(&own_exe()?, limit, config_chain, args, ancestors).await
}

pub(super) async fn start_sub_agent_with(
    exe: &Path,
    limit: Duration,
    config_chain: &[PathBuf],
    args: &RunArgs,
    ancestors: &[AgentId],
) -> Result<SubAgent> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    let Link { tx, mut rx, .. } = link::open(ours)?;
    launch(
        exe,
        config_chain,
        args,
        ancestors,
        Stdio::from(std::os::fd::OwnedFd::from(theirs)),
        &["--sub-agent"],
    )?;
    let failed = |why: String| Err(AppError::Other(why));
    match tokio::time::timeout(limit, rx.recv()).await {
        Ok(Some(ToMain::Hello { protocol, .. })) if protocol != link::PROTOCOL => {
            failed("agent-cli was replaced; restart it".to_string())
        }
        Ok(Some(ToMain::Hello { id, pid, model, .. })) => Ok(SubAgent {
            id,
            pid,
            model,
            to_sub: tx,
            from_sub: rx,
        }),
        Ok(Some(ToMain::StartFailed { message })) => failed(message),
        Ok(Some(_)) => failed("the sub-agent did not introduce itself".to_string()),
        Ok(None) => failed("the sub-agent ended before it was ready".to_string()),
        Err(_) => failed(format!(
            "the sub-agent was not ready within {} s",
            limit.as_secs()
        )),
    }
}
