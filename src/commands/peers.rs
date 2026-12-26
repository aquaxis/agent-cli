//! The running agents: list them, stop them, talk to them.

use std::path::Path;
use std::time::Duration;

use crate::config::Config;
use crate::error::{AppError, Result};
use crate::id::AgentId;
use crate::ipc::registry::RegistryEntry;
use crate::ipc::{client, registry, reply_result, IpcMessage};

/// Stop a running peer by id or name.
pub async fn stop(cfg: &Config, peer: &str) -> Result<()> {
    println!("{}", stop_peer(&cfg.registry_dir()?, peer).await?);
    Ok(())
}

/// What became of an agent that was asked to stop.
pub enum Stop {
    /// It is gone.
    Done,
    /// It has the request and had not ended when the wait was over.
    Draining,
    /// It could not be reached and was sent SIGTERM.
    Signalled,
}

/// [`request_stop`], with the outcome as text. Shared by the `stop` subcommand
/// and the REPL's `/stop`. It is never printed here: the REPL owns its screen.
pub async fn stop_peer(registry_dir: &Path, peer: &str) -> Result<String> {
    let (entry, outcome) = request_stop(registry_dir, peer).await?;
    Ok(match outcome {
        Stop::Done => format!("stopped: {} ({peer})", entry.id),
        Stop::Draining => format!("stop queued: {} ({peer}) still draining", entry.id),
        Stop::Signalled => format!("sent SIGTERM to {} (pid {})", entry.id, entry.pid),
    })
}

/// Resolve `peer` in `registry_dir` and request a graceful shutdown over IPC;
/// on transport failure, fall back to SIGTERM by the registered pid.
///
/// The IPC ack means "received", not "stopped": the agent may still be
/// draining its current turn (a bounded grace, shorter than the agent's own
/// `SHUTDOWN_DRAIN_TIMEOUT`). The reported result is the truth: the entry is
/// polled until the registry no longer resolves it.
pub async fn request_stop(registry_dir: &Path, peer: &str) -> Result<(RegistryEntry, Stop)> {
    let entry = registry::resolve_peer(registry_dir, peer)?;
    match client::send(&entry.socket, &IpcMessage::Shutdown).await {
        Ok(IpcMessage::Ack { .. }) => {
            let deadline = tokio::time::Instant::now() + STOP_POLL_TIMEOUT;
            loop {
                if registry::resolve_peer(registry_dir, peer).is_err() {
                    return Ok((entry, Stop::Done));
                }
                if tokio::time::Instant::now() >= deadline {
                    return Ok((entry, Stop::Draining));
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        other => {
            // Transport failed or unexpected reply: fall back to SIGTERM by pid.
            let rc = unsafe { libc::kill(entry.pid as libc::pid_t, libc::SIGTERM) };
            if rc == 0 {
                Ok((entry, Stop::Signalled))
            } else {
                Err(AppError::Other(format!(
                    "failed to stop {} ({peer}); ipc reply: {other:?}",
                    entry.id
                )))
            }
        }
    }
}

/// How long `request_stop` polls the registry for the agent's actual exit before
/// reporting that stop is still draining.
const STOP_POLL_TIMEOUT: Duration = Duration::from_secs(6);

pub async fn list(cfg: &Config, group_filter: Option<&str>) -> Result<()> {
    let dir = cfg.registry_dir()?;
    let mut entries = registry::list_entries(&dir)?;
    if let Some(g) = group_filter {
        entries.retain(|e| e.group.as_ref().map(|gid| gid.as_str()) == Some(g));
    }
    if entries.is_empty() {
        match group_filter {
            Some(g) => println!("no agents running in group {g}."),
            None => println!("no agents running."),
        }
        return Ok(());
    }
    let rows: Vec<[String; 7]> = entries
        .into_iter()
        .map(|e| {
            let role = e
                .persona
                .as_ref()
                .map(|p| p.role.clone())
                .unwrap_or_default();
            let skills = e
                .persona
                .as_ref()
                .map(|p| p.skills.join(", "))
                .unwrap_or_default();
            [
                e.id.to_string(),
                e.name.clone().unwrap_or_else(|| "-".into()),
                e.group.map(|g| g.to_string()).unwrap_or_else(|| "-".into()),
                e.provider,
                e.model,
                role,
                skills,
            ]
        })
        .collect();
    let headers = ["ID", "NAME", "GROUP", "PROVIDER", "MODEL", "ROLE", "SKILLS"];
    let mut widths = headers.map(|s| s.len());
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            if cell.chars().count() > widths[i] {
                widths[i] = cell.chars().count();
            }
        }
    }
    let render = |cells: &[String; 7]| -> String {
        cells
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{:<width$}", c, width = widths[i]))
            .collect::<Vec<_>>()
            .join("  ")
    };
    let header_row: [String; 7] = headers.map(|s| s.to_string());
    println!("{}", render(&header_row));
    for row in &rows {
        println!("{}", render(row));
    }
    Ok(())
}

/// One detected cohort: a group (or the ungrouped bucket) and its live members.
pub struct GroupSummary {
    /// The group id, or `None` for the ungrouped bucket.
    pub group: Option<crate::id::GroupId>,
    pub members: Vec<RegistryEntry>,
}

/// Detect the groups currently running by aggregating the live registry entries
/// (`list_entries` already reaps dead pids / missing sockets, so a group appears
/// iff at least one member process is alive). Grouped buckets come first, sorted
/// by group id; the ungrouped (`None`) bucket, if any, is last — a deterministic
/// order so callers and tests are stable.
pub fn group_summary(registry_dir: &Path) -> Result<Vec<GroupSummary>> {
    Ok(aggregate_groups(registry::list_entries(registry_dir)?))
}

/// Pure aggregation of registry entries into deterministic group buckets:
/// grouped buckets sorted by id first, the ungrouped (`None`) bucket last.
pub(super) fn aggregate_groups(entries: Vec<RegistryEntry>) -> Vec<GroupSummary> {
    let mut grouped: std::collections::BTreeMap<String, Vec<RegistryEntry>> =
        std::collections::BTreeMap::new();
    let mut ungrouped: Vec<RegistryEntry> = Vec::new();
    for e in entries {
        match &e.group {
            Some(g) => grouped.entry(g.to_string()).or_default().push(e),
            None => ungrouped.push(e),
        }
    }
    let mut out: Vec<GroupSummary> = grouped
        .into_iter()
        .map(|(g, members)| GroupSummary {
            group: Some(crate::id::GroupId(g)),
            members,
        })
        .collect();
    if !ungrouped.is_empty() {
        out.push(GroupSummary {
            group: None,
            members: ungrouped,
        });
    }
    out
}

pub async fn groups(cfg: &Config) -> Result<()> {
    let dir = cfg.registry_dir()?;
    let summary = group_summary(&dir)?;
    if summary.is_empty() {
        println!("no agents running.");
        return Ok(());
    }
    let rows: Vec<[String; 3]> = summary
        .iter()
        .map(|s| {
            let group = s
                .group
                .as_ref()
                .map(|g| g.to_string())
                .unwrap_or_else(|| "-".into());
            let agents = s
                .members
                .iter()
                .map(|m| m.name.clone().unwrap_or_else(|| m.id.to_string()))
                .collect::<Vec<_>>()
                .join(", ");
            [group, s.members.len().to_string(), agents]
        })
        .collect();
    let headers = ["GROUP", "MEMBERS", "AGENTS"];
    let mut widths = headers.map(|s| s.len());
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            if cell.chars().count() > widths[i] {
                widths[i] = cell.chars().count();
            }
        }
    }
    let render = |cells: &[String; 3]| -> String {
        cells
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{:<width$}", c, width = widths[i]))
            .collect::<Vec<_>>()
            .join("  ")
    };
    let header_row: [String; 3] = headers.map(|s| s.to_string());
    println!("{}", render(&header_row));
    for row in &rows {
        println!("{}", render(row));
    }
    Ok(())
}

pub async fn send(cfg: &Config, peer: &str, text: &str) -> Result<()> {
    let dir = cfg.registry_dir()?;
    let target = registry::resolve_peer(&dir, peer)?;
    let me = AgentId::new();
    let msg = IpcMessage::Prompt {
        from: me,
        from_name: Some("cli-send".into()),
        text: text.to_string(),
        reply_to: None,
    };
    match client::send(&target.socket, &msg).await? {
        IpcMessage::Ack { .. } => {
            println!("delivered to {}", target.id);
            Ok(())
        }
        IpcMessage::Error { message } => Err(AppError::ipc(message)),
        other => Err(AppError::ipc(format!("unexpected response: {:?}", other))),
    }
}

pub async fn ask_and_receive(
    cfg: &Config,
    peer: &str,
    text: &str,
    timeout_secs: u64,
) -> Result<String> {
    use crate::ipc::server::IpcServer;

    let dir = cfg.registry_dir()?;
    let target = registry::resolve_peer(&dir, peer)?;
    let me = AgentId::new();

    let reply_dir = tempfile::tempdir()?;
    let reply_socket = reply_dir.path().join("reply.sock");
    let mut reply_server = IpcServer::bind(reply_socket.clone()).await?;
    let mut reply_rx = reply_server.take_rx().expect("rx available after bind");

    let msg = IpcMessage::Prompt {
        from: me,
        from_name: Some("cli-ask".into()),
        text: text.to_string(),
        reply_to: Some(reply_socket.clone()),
    };
    match client::send(&target.socket, &msg).await? {
        IpcMessage::Ack { .. } => {}
        IpcMessage::Error { message } => return Err(AppError::ipc(message)),
        other => return Err(AppError::ipc(format!("unexpected response: {:?}", other))),
    }

    let result = tokio::time::timeout(Duration::from_secs(timeout_secs), reply_rx.recv()).await;

    drop(reply_server);
    drop(reply_dir);

    match result {
        Ok(Some(IpcMessage::PromptReply {
            text,
            outcome,
            cut_off,
            ..
        })) => {
            for notice in cut_off {
                eprintln!("warning: {notice}");
            }
            reply_result(text, outcome).map_err(AppError::Other)
        }
        Ok(Some(other)) => Err(AppError::ipc(format!("unexpected reply: {:?}", other))),
        Ok(None) => Err(AppError::ipc("reply channel closed without response")),
        Err(_) => Err(AppError::ipc(format!(
            "timed out waiting for reply after {timeout_secs}s"
        ))),
    }
}

pub async fn ask(cfg: &Config, peer: &str, text: &str, timeout_secs: u64) -> Result<()> {
    let response = ask_and_receive(cfg, peer, text, timeout_secs).await?;
    println!("{}", response);
    Ok(())
}
