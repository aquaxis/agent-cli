use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::ai;
use crate::cli::RunArgs;
use crate::config::{Config, ConfigSource};
use crate::error::{AppError, Result};
use crate::id::AgentId;
use crate::ipc::link::{self, Link, ToMain, ToSub};
use crate::ipc::registry::RegistryEntry;
use crate::ipc::{client, registry, reply_result, IpcMessage};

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

fn startable(reported: PathBuf) -> PathBuf {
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
    if args.await_hand_over {
        cmd.arg("--await-hand-over");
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

async fn start_sub_agent_with(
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

/// Stop a running peer by id or name.
pub async fn stop(cfg: &Config, peer: &str) -> Result<()> {
    println!("{}", stop_peer(&cfg.registry_dir()?, peer).await?);
    Ok(())
}

/// Resolve `peer` in `registry_dir` and request a graceful shutdown over IPC;
/// on transport failure, fall back to SIGTERM by the registered pid. Shared by
/// the `stop` subcommand, the REPL's `/stop` command and the `stop_agent` tool.
/// The outcome is returned as text and never printed here: the REPL owns its
/// screen, and a tool call has no business writing to it.
///
/// The IPC ack means "received", not "stopped": the agent may still be
/// draining its current turn (a bounded grace, shorter than the agent's own
/// `SHUTDOWN_DRAIN_TIMEOUT`). The reported result is the truth: the entry is
/// polled until the registry no longer resolves it.
pub async fn stop_peer(registry_dir: &Path, peer: &str) -> Result<String> {
    let entry = registry::resolve_peer(registry_dir, peer)?;
    match client::send(&entry.socket, &IpcMessage::Shutdown).await {
        Ok(IpcMessage::Ack { .. }) => {
            let deadline = tokio::time::Instant::now() + STOP_POLL_TIMEOUT;
            loop {
                if registry::resolve_peer(registry_dir, peer).is_err() {
                    return Ok(format!("stopped: {} ({peer})", entry.id));
                }
                if tokio::time::Instant::now() >= deadline {
                    return Ok(format!("stop queued: {} ({peer}) still draining", entry.id));
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        other => {
            // Transport failed or unexpected reply: fall back to SIGTERM by pid.
            let rc = unsafe { libc::kill(entry.pid as libc::pid_t, libc::SIGTERM) };
            if rc == 0 {
                Ok(format!("sent SIGTERM to {} (pid {})", entry.id, entry.pid))
            } else {
                Err(AppError::Other(format!(
                    "failed to stop {} ({peer}); ipc reply: {other:?}",
                    entry.id
                )))
            }
        }
    }
}

/// How long `stop_peer` polls the registry for the agent's actual exit before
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
fn aggregate_groups(entries: Vec<RegistryEntry>) -> Vec<GroupSummary> {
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
        Ok(Some(IpcMessage::PromptReply { text, outcome, .. })) => {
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

pub async fn providers(cfg: &Config) -> Result<()> {
    println!("Active provider: {}", cfg.provider.kind);
    println!();
    println!("Supported backends:");
    for kind in ai::SUPPORTED {
        let entry = cfg.provider_entry(kind);
        let model = entry
            .and_then(|e| e.model.clone())
            .unwrap_or_else(|| "-".into());
        let key_status = match (*kind, entry) {
            ("claude", Some(e)) | ("codex", Some(e)) | ("strata", Some(e)) => {
                match &e.api_key_env {
                    Some(env) => match std::env::var(env) {
                        Ok(_) => format!("env {env}: set"),
                        Err(_) => format!("env {env}: NOT set"),
                    },
                    None => "no api_key_env configured (keyless)".into(),
                }
            }
            ("ollama", Some(_)) | ("llama.cpp", Some(_)) => "local server".into(),
            // No API key of its own: it runs the Claude Code CLI, which brings
            // its own authentication. What matters is whether the binary exists.
            ("claude-cli", entry) => {
                let raw = entry
                    .and_then(|e| e.bin.clone())
                    .unwrap_or_else(|| "claude".into());
                match ai::claude_code::resolve_bin(&raw) {
                    Ok(path) => format!("bin {}", path.display()),
                    Err(_) => format!("bin {raw}: NOT found"),
                }
            }
            // Same shape as claude-cli: no api_key_env — the provider runs
            // the codex CLI, which carries its own authentication. What
            // matters is whether the binary exists.
            ("codex-cli", entry) => {
                let raw = entry
                    .and_then(|e| e.bin.clone())
                    .unwrap_or_else(|| "codex".into());
                match ai::codex_code::resolve_bin(&raw) {
                    Ok(path) => format!("bin {}", path.display()),
                    Err(_) => format!("bin {raw}: NOT found"),
                }
            }
            (_, _) => "no config".into(),
        };
        println!("  - {kind:<12} model={model:<20} {key_status}");
    }
    Ok(())
}

/// `agent-cli mcp list` — connect to the configured MCP servers and print each
/// server's status and the tools it exposes (namespaced `mcp__<server>__<tool>`).
/// A server that fails to connect is reported but does not abort the command.
pub async fn mcp_list(cfg: &Config) -> Result<()> {
    if cfg.mcp.servers.is_empty() {
        println!("No MCP servers configured. Add a [[mcp.servers]] entry to your config.");
        return Ok(());
    }
    for probe in crate::mcp::probe_all(&cfg.mcp).await {
        if !probe.enabled {
            println!("- {} (disabled)", probe.name);
            continue;
        }
        match probe.outcome {
            Ok(tools) => {
                println!("- {} ({} tool(s))", probe.name, tools.len());
                for t in tools {
                    println!("    {t}");
                }
            }
            Err(e) => println!("- {} ERROR: {e}", probe.name),
        }
    }
    Ok(())
}

pub async fn doctor(cfg: &mut Config, source: &ConfigSource) -> Result<()> {
    let mut all_ok = true;
    // The whole chain, lowest priority first. A value that surprises someone is
    // usually a value from a layer they forgot they had.
    for (i, path) in source.chain().iter().enumerate() {
        let rank = if i + 1 == source.chain().len() {
            "config path     "
        } else {
            "config base     "
        };
        let state = if path.exists() { "" } else { "  (absent)" };
        println!("[doctor] {rank}: {}{state}", path.display());
    }
    println!("[doctor] config explicit : {}", source.from_explicit);
    report_permissions(cfg);
    for line in clipboard_report(&cfg.ui.copy_command, crate::clip::in_tmux()) {
        println!("{line}");
    }

    // MCP servers check (fail-soft: a bad server is reported here but never
    // aborts startup — see `mcp::connect_all`).
    if !cfg.mcp.servers.is_empty() {
        println!("[doctor] mcp servers     :");
        for probe in crate::mcp::probe_all(&cfg.mcp).await {
            if !probe.enabled {
                println!("[doctor]   {} ... DISABLED", probe.name);
                continue;
            }
            match probe.outcome {
                Ok(tools) => {
                    println!("[doctor]   {} ... OK ({} tool(s))", probe.name, tools.len())
                }
                Err(e) => {
                    println!("[doctor]   {} ... FAIL ({e})", probe.name);
                    all_ok = false;
                }
            }
        }
    }

    // Provider check (before normalization so opencode-go appears as-is)
    let kind = cfg.provider.kind.as_str();
    print!("[doctor] provider kind   : {kind} ... ");
    match ai::SUPPORTED.contains(&kind) {
        true => println!("OK"),
        false => {
            println!("UNKNOWN provider");
            all_ok = false;
        }
    }

    // Normalize opencode-go → opencode with Go defaults before further checks
    cfg.apply_opencode_go_defaults();
    // Normalize strata → codex with Strata defaults before further checks
    cfg.apply_strata_defaults();

    // Claude Code check: this backend has no api_key_env — it drives the
    // `claude` CLI, which carries its own authentication. Check the binary.
    let kind = cfg.provider.kind.as_str();
    if kind == "claude-cli" {
        let raw = cfg
            .provider_entry(kind)
            .and_then(|e| e.bin.clone())
            .unwrap_or_else(|| "claude".into());
        print!("[doctor] claude binary   : {raw} ... ");
        match ai::claude_code::resolve_bin(&raw) {
            Ok(path) => {
                let version = tokio::time::timeout(
                    Duration::from_secs(20),
                    tokio::process::Command::new(&path)
                        .arg("--version")
                        .output(),
                )
                .await;
                match version {
                    Ok(Ok(out)) if out.status.success() => println!(
                        "OK ({}, {})",
                        path.display(),
                        String::from_utf8_lossy(&out.stdout).trim()
                    ),
                    Ok(Ok(out)) => {
                        println!("FAIL (exit {} at {})", out.status, path.display());
                        all_ok = false;
                    }
                    Ok(Err(e)) => {
                        println!("FAIL ({e})");
                        all_ok = false;
                    }
                    Err(_) => {
                        println!("FAIL (--version timed out)");
                        all_ok = false;
                    }
                }
            }
            Err(e) => {
                println!("NOT found");
                println!("[doctor]   {e}");
                all_ok = false;
            }
        }
    }

    // Codex Code check: same shape as claude-cli — no api_key_env of its
    // own; the `codex` CLI carries the authentication. Check the binary.
    let kind = cfg.provider.kind.as_str();
    if kind == "codex-cli" {
        let raw = cfg
            .provider_entry(kind)
            .and_then(|e| e.bin.clone())
            .unwrap_or_else(|| "codex".into());
        print!("[doctor] codex binary    : {raw} ... ");
        match ai::codex_code::resolve_bin(&raw) {
            Ok(path) => {
                let version = tokio::time::timeout(
                    Duration::from_secs(20),
                    tokio::process::Command::new(&path)
                        .arg("--version")
                        .output(),
                )
                .await;
                match version {
                    Ok(Ok(out)) if out.status.success() => println!(
                        "OK ({}, {})",
                        path.display(),
                        String::from_utf8_lossy(&out.stdout).trim()
                    ),
                    Ok(Ok(out)) => {
                        println!("FAIL (exit {} at {})", out.status, path.display());
                        all_ok = false;
                    }
                    Ok(Err(e)) => {
                        println!("FAIL ({e})");
                        all_ok = false;
                    }
                    Err(_) => {
                        println!("FAIL (--version timed out)");
                        all_ok = false;
                    }
                }
            }
            Err(e) => {
                println!("NOT found");
                println!("[doctor]   {e}");
                all_ok = false;
            }
        }
    }

    // API key check (if applicable)
    let kind = cfg.provider.kind.as_str();
    if let Some(entry) = cfg.provider_entry(kind) {
        if let Some(env) = &entry.api_key_env {
            print!("[doctor] api key env     : {env} ... ");
            match std::env::var(env) {
                Ok(_) => println!("set"),
                Err(_) => {
                    println!("NOT set");
                    if matches!(kind, "claude" | "codex" | "strata") {
                        all_ok = false;
                    }
                }
            }
        }
    }

    // Registry dir
    let reg_dir = cfg.registry_dir()?;
    print!("[doctor] registry dir    : {} ... ", reg_dir.display());
    match std::fs::create_dir_all(&reg_dir) {
        Ok(_) => println!("OK"),
        Err(e) => {
            println!("ERROR ({e})");
            all_ok = false;
        }
    }

    // Log dir
    let log_dir = cfg.log_dir()?;
    print!("[doctor] log dir         : {} ... ", log_dir.display());
    match std::fs::create_dir_all(&log_dir) {
        Ok(_) => println!("OK"),
        Err(e) => {
            println!("ERROR ({e})");
            all_ok = false;
        }
    }

    // Bash check
    print!("[doctor] bash            : ");
    match tokio::process::Command::new("bash")
        .arg("-c")
        .arg("echo agent-cli")
        .output()
        .await
    {
        Ok(o) if o.status.success() => println!("OK"),
        Ok(o) => {
            println!(
                "FAIL (exit={:?}, stderr={})",
                o.status.code(),
                String::from_utf8_lossy(&o.stderr)
            );
            all_ok = false;
        }
        Err(e) => {
            println!("FAIL ({e})");
            all_ok = false;
        }
    }

    // Provider connectivity (best-effort).
    // Cloud routing models (e.g. ollama's `*:cloud` tag) can take tens of seconds on cold start,
    // so we use the same 60-second timeout as selftest Stage 1.
    println!("[doctor] provider conn   :");
    let provider = match ai::build(cfg, source) {
        Ok(p) => p,
        Err(e) => {
            print_provider_error("[doctor]   ", &e);
            all_ok = false;
            return finish(all_ok);
        }
    };
    let messages = vec![ai::Message::User {
        content: "ping".into(),
    }];
    let conn = tokio::time::timeout(
        Duration::from_secs(60),
        provider.complete_stream(&messages, &[]),
    )
    .await;
    match conn {
        Ok(Ok(_)) => println!("[doctor]   OK (stream initiated)"),
        Ok(Err(e)) => {
            print_provider_error("[doctor]   ", &e);
            all_ok = false;
        }
        Err(_) => {
            println!("[doctor]   TIMEOUT (>60s)");
            all_ok = false;
        }
    }

    finish(all_ok)
}

/// Print multi-line details of `AppError::Provider` to stdout with indentation. Since
/// `ProviderError::Display` returns a string containing newlines, each line gets a prefix.
fn print_provider_error(indent: &str, e: &AppError) {
    let s = e.to_string();
    let mut iter = s.lines();
    if let Some(first) = iter.next() {
        println!("{indent}FAIL: {first}");
    }
    for line in iter {
        println!("{indent}  {line}");
    }
}

fn finish(ok: bool) -> Result<()> {
    if ok {
        println!("[doctor] result          : OK");
        Ok(())
    } else {
        println!("[doctor] result          : FAIL");
        Err(AppError::Other("doctor reported failures".into()))
    }
}

pub async fn selftest(
    cfg: &Config,
    source: &ConfigSource,
    provider_override: Option<&str>,
) -> Result<()> {
    let mut cfg = cfg.clone();
    if let Some(p) = provider_override {
        cfg.apply_overrides(Some(p), None);
    }
    cfg.apply_opencode_go_defaults();
    cfg.apply_strata_defaults();
    let mut all_ok = true;
    let mut stage1_ok = false;

    println!("[selftest] stage 1 (provider OK round-trip)");
    match stage_provider_ok(&mut cfg, source).await {
        Ok(()) => stage1_ok = true,
        Err(e) => {
            print_provider_error("[selftest]   ", &e);
            all_ok = false;
        }
    }

    println!("[selftest] stage 2 (tool execution: bash)");
    if let Err(e) = stage_bash_tool(&cfg).await {
        println!("[selftest]   FAIL ({e})");
        all_ok = false;
    }

    println!("[selftest] stage 3 (IPC round-trip)");
    if let Err(e) = stage_ipc_roundtrip().await {
        println!("[selftest]   FAIL ({e})");
        all_ok = false;
    }

    println!("[selftest] stage 4 (subprocess registration + IPC)");
    if let Err(e) = stage_subprocess_ipc().await {
        println!("[selftest]   FAIL ({e})");
        all_ok = false;
    }

    println!("[selftest] stage 5 (subprocess peer prompt + AI response)");
    if !stage1_ok {
        println!("[selftest]   SKIP (stage 1 failed, provider unreachable)");
    } else if let Err(e) = stage_subprocess_ai_response(&cfg).await {
        println!("[selftest]   FAIL ({e})");
        all_ok = false;
    }

    if all_ok {
        println!("[selftest] result  : OK");
        Ok(())
    } else {
        println!("[selftest] result  : FAIL");
        Err(AppError::Other("selftest reported failures".into()))
    }
}

async fn stage_provider_ok(cfg: &mut Config, source: &ConfigSource) -> Result<()> {
    use futures::StreamExt;
    let provider = ai::build(cfg, source)?;
    let messages = vec![
        ai::Message::System {
            content: "You are a tester. Respond with exactly the literal text OK.".into(),
        },
        ai::Message::User {
            content: "Reply with the literal text OK.".into(),
        },
    ];
    let mut stream = provider.complete_stream(&messages, &[]).await?;
    let mut buf = String::new();
    let timed = tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(ev) = stream.next().await {
            match ev {
                ai::ProviderEvent::Text { delta } => buf.push_str(&delta),
                ai::ProviderEvent::Done => break,
                ai::ProviderEvent::Error { message } => {
                    return Err(AppError::provider(provider.name(), message));
                }
                _ => {}
            }
        }
        Ok::<_, AppError>(())
    })
    .await;
    match timed {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            return Err(AppError::provider(provider.name(), "selftest timed out"));
        }
    }
    println!(
        "[selftest]   provider: {} model={}",
        provider.name(),
        provider.model()
    );
    println!("[selftest]   response: {}", buf.trim());
    if !buf.to_uppercase().contains("OK") {
        return Err(AppError::Other("response did not contain OK token".into()));
    }
    println!("[selftest]   stage 1 ok");
    Ok(())
}

async fn stage_bash_tool(cfg: &Config) -> Result<()> {
    use crate::tools::{ToolCtx, ToolRegistry};
    let tools = ToolRegistry::build(cfg, None, None);
    let tool = tools
        .get("bash")
        .ok_or_else(|| AppError::Other("bash tool is not enabled".into()))?;
    let ctx = ToolCtx {
        self_id: crate::id::AgentId::new(),
        group: None,
        registry_dir: std::path::PathBuf::from("/tmp/agent-cli-selftest-noop"),
        config_source: Default::default(),
        event_tx: None,
        ancestors: Vec::new(),
        spawn_limits: crate::swarm::SpawnLimits::from(&cfg.spawn),
        spawn_exit_when_idle: cfg.spawn.exit_when_idle,
    };
    let out = tool
        .invoke(serde_json::json!({"command": "echo selftest"}), &ctx)
        .await?;
    if !out.ok {
        return Err(AppError::Other(format!(
            "bash tool returned failure: {}",
            out.content
        )));
    }
    if !out.content.contains("selftest") {
        return Err(AppError::Other(format!(
            "bash tool did not echo selftest: {}",
            out.content
        )));
    }
    println!("[selftest]   stage 2 ok (bash tool executed)");
    Ok(())
}

async fn stage_ipc_roundtrip() -> Result<()> {
    use crate::ipc::{client, server::IpcServer, IpcMessage};
    use tempfile::TempDir;
    let dir = TempDir::new().map_err(|e| AppError::Other(e.to_string()))?;
    let path = dir.path().join("selftest.sock");
    let _server = IpcServer::bind(path.clone()).await?;
    let resp = client::send(&path, &IpcMessage::Ping).await?;
    match resp {
        IpcMessage::Pong => {
            println!("[selftest]   stage 3 ok (Ping/Pong)");
            Ok(())
        }
        other => Err(AppError::Other(format!(
            "unexpected IPC response: {:?}",
            other
        ))),
    }
}

/// A staged child agent: the temp tree the child's config names and the process.
///
/// `registry_dir` and `log_dir` are kept because the stages' verdicts read
/// them: the IPC stage checks the registry meta file is gone after the EOF
/// exit, and the AI stage watches the child's log directory for its answer.
/// `dir` is kept last so dropping it removes the tree after the verdicts.
struct StagedChild {
    registry_dir: std::path::PathBuf,
    log_dir: std::path::PathBuf,
    child: tokio::process::Child,
    entry: crate::ipc::registry::RegistryEntry,
    _dir: tempfile::TempDir,
}

/// What the staged child runs with. `UnreachableOllama` composes the IPC
/// stage's TOML at the staged paths (an unreachable provider, so the child
/// never calls out; the paths exist only after the layout, so the helper
/// builds the string itself). `CloneOf` overrides the runtime paths in a
/// caller's config and keeps the provider, so the AI stage's child calls the
/// real LLM.
enum StagedChildConfig<'a> {
    UnreachableOllama,
    CloneOf(&'a Config),
}

/// Stage a child `agent-cli run` process for the selftest stages: resolve the
/// running executable, lay out `reg` / `log` / `agents` under a fresh tempdir,
/// write the child's config there (`config`), spawn it with `--name name` and
/// tool approval auto-answered (stdin piped so the EOF-termination stage can
/// close it, stdout/stderr silenced), and wait for the child's registry entry
/// to appear under that name before returning.
async fn stage_subprocess(
    config: StagedChildConfig<'_>,
    name: &str,
    register_timeout: Duration,
) -> Result<StagedChild> {
    use std::process::Stdio;

    let exe = std::env::current_exe().map_err(|e| AppError::Other(format!("current_exe: {e}")))?;
    let dir = tempfile::TempDir::new().map_err(|e| AppError::Other(e.to_string()))?;
    let cfg_path = dir.path().join("child.toml");
    let registry_dir = dir.path().join("reg");
    let log_dir = dir.path().join("log");
    let agents_dir = dir.path().join("agents");
    std::fs::create_dir_all(&registry_dir)?;
    std::fs::create_dir_all(&log_dir)?;
    std::fs::create_dir_all(&agents_dir)?;

    let toml_str = match config {
        StagedChildConfig::UnreachableOllama => {
            // Use ollama with an unreachable base_url so the child does not
            // call external APIs.
            format!(
                r#"[provider]
kind = "ollama"

[provider.ollama]
model = "selftest"
base_url = "http://127.0.0.1:65535"

[runtime]
auto_approve_tools = true
log_dir = {log_dir:?}
registry_dir = {registry_dir:?}
agents_dir = {agents_dir:?}

[tools]
enabled = []
"#,
                log_dir = log_dir.display().to_string(),
                registry_dir = registry_dir.display().to_string(),
                agents_dir = agents_dir.display().to_string(),
            )
        }
        StagedChildConfig::CloneOf(base) => {
            // Copy the original cfg, replacing only registry_dir / log_dir / agents_dir with temp paths.
            // Provider settings (base_url, model, API key env) are kept as-is so the child calls the real LLM.
            let mut child_cfg = base.clone();
            child_cfg.runtime.registry_dir = registry_dir.display().to_string();
            child_cfg.runtime.log_dir = log_dir.display().to_string();
            child_cfg.runtime.agents_dir = agents_dir.display().to_string();
            child_cfg.runtime.persona_file = String::new();
            child_cfg.runtime.auto_approve_tools = true;
            // Tools are unnecessary (the AI just needs to respond to the peer prompt with text)
            child_cfg.tools.enabled = Vec::new();
            toml::to_string_pretty(&child_cfg)
                .map_err(|e| AppError::Other(format!("serialize child config: {e}")))?
        }
    };
    std::fs::write(&cfg_path, toml_str)?;

    let mut child = tokio::process::Command::new(&exe)
        .arg("--config")
        .arg(&cfg_path)
        .arg("run")
        .arg("--name")
        .arg(name)
        .arg("--auto-approve-tools")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| AppError::Other(format!("spawn child: {e}")))?;

    // Wait for the child to register, poll every 100 ms until the deadline
    // (the twins used 5 s and 10 s; the spec pins the wait into the caller).
    let deadline = std::time::Instant::now() + register_timeout;
    let entry = loop {
        let entries = crate::ipc::registry::list_entries(&registry_dir).unwrap_or_default();
        if let Some(e) = entries
            .into_iter()
            .find(|e| e.name.as_deref() == Some(name))
        {
            break e;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill().await;
            return Err(AppError::Other(format!(
                "child agent did not register within {}",
                format_duration_secs(register_timeout)
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };

    Ok(StagedChild {
        registry_dir,
        log_dir,
        child,
        entry,
        _dir: dir,
    })
}

/// The registration-timeout message's seconds spelling, matching the twins'
/// original "within 5s" / "within 10s" faces.
fn format_duration_secs(d: Duration) -> String {
    format!("{}s", d.as_secs())
}

async fn stage_subprocess_ipc() -> Result<()> {
    use crate::ipc::client;
    use crate::ipc::IpcMessage;

    let mut stage = stage_subprocess(
        StagedChildConfig::UnreachableOllama,
        "selftest-child",
        Duration::from_secs(5),
    )
    .await?;
    let entry = stage.entry;

    // Ping/Pong
    let ping_resp = client::send(&entry.socket, &IpcMessage::Ping).await;
    // Prompt/Ack
    let prompt_resp = client::send(
        &entry.socket,
        &IpcMessage::Prompt {
            from: crate::id::AgentId::new(),
            from_name: Some("selftest-driver".into()),
            text: "selftest-prompt".into(),
            reply_to: None,
        },
    )
    .await;

    // Child termination: closing stdin causes EOF, which breaks the REPL loop.
    // Regression test for app termination: verify the child exits on its own.
    drop(stage.child.stdin.take());
    let exited_naturally = tokio::time::timeout(Duration::from_secs(3), stage.child.wait())
        .await
        .is_ok();
    // Kill just in case (harmless if already exited)
    let _ = stage.child.kill().await;

    let ping_resp = ping_resp.map_err(|e| AppError::Other(format!("ipc send (Ping): {e}")))?;
    if !matches!(ping_resp, IpcMessage::Pong) {
        return Err(AppError::Other(format!(
            "unexpected IPC response (Ping): {:?}",
            ping_resp
        )));
    }
    let prompt_resp =
        prompt_resp.map_err(|e| AppError::Other(format!("ipc send (Prompt): {e}")))?;
    if !matches!(prompt_resp, IpcMessage::Ack { .. }) {
        return Err(AppError::Other(format!(
            "unexpected IPC response (Prompt): {:?}",
            prompt_resp
        )));
    }
    if !exited_naturally {
        return Err(AppError::Other(
            "child agent did not exit on stdin EOF within 3s".into(),
        ));
    }
    // Verify socket and registry meta are cleaned up after exit
    if entry.socket.exists() {
        return Err(AppError::Other(format!(
            "socket file remained after exit: {}",
            entry.socket.display()
        )));
    }
    let meta_path = stage
        .registry_dir
        .join(format!("{}.json", entry.id.as_str()));
    if meta_path.exists() {
        return Err(AppError::Other(format!(
            "registry meta file remained after exit: {}",
            meta_path.display()
        )));
    }
    println!(
        "[selftest]   stage 4 ok (subprocess {} registered, Ping/Pong + Prompt/Ack, EOF clean exit)",
        entry.id
    );
    Ok(())
}

async fn stage_subprocess_ai_response(cfg: &Config) -> Result<()> {
    use crate::ipc::{client, IpcMessage};

    let mut stage = stage_subprocess(
        StagedChildConfig::CloneOf(cfg),
        "selftest-peer",
        Duration::from_secs(10),
    )
    .await?;
    let entry = stage.entry;

    // Send prompt (a short instruction likely to produce a response)
    let prompt_msg = IpcMessage::Prompt {
        from: crate::id::AgentId::new(),
        from_name: Some("selftest-driver".into()),
        text: "Reply with a single word: HELLO".into(),
        reply_to: None,
    };
    let send_resp = client::send(&entry.socket, &prompt_msg).await;

    // Wait for an assistant entry in the child's log directory (up to 90 seconds)
    let agent_log_dir = stage.log_dir.join(entry.id.as_str());
    let observed = wait_for_assistant_log(&agent_log_dir, Duration::from_secs(90)).await;

    // Cleanup
    drop(stage.child.stdin.take());
    let _ = tokio::time::timeout(Duration::from_secs(5), stage.child.wait()).await;
    let _ = stage.child.kill().await;

    let send_resp = send_resp.map_err(|e| AppError::Other(format!("send Prompt: {e}")))?;
    if !matches!(send_resp, IpcMessage::Ack { .. }) {
        return Err(AppError::Other(format!(
            "unexpected response to Prompt: {:?}",
            send_resp
        )));
    }
    match observed {
        Some(text) => {
            let preview: String = text.chars().take(80).collect();
            println!(
                "[selftest]   stage 5 ok (peer responded: \"{preview}{}\")",
                if text.chars().count() > 80 { "..." } else { "" }
            );
            Ok(())
        }
        None => Err(AppError::Other(
            "no assistant response observed within 90s".into(),
        )),
    }
}

/// Watch the specified agent log directory and return the text of the first JSON Lines
/// entry with `kind=assistant`. Returns `None` on timeout.
async fn wait_for_assistant_log(dir: &std::path::Path, timeout: Duration) -> Option<String> {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if let Ok(read_dir) = std::fs::read_dir(dir) {
            for entry in read_dir.flatten() {
                let p = entry.path();
                if p.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                    continue;
                }
                if let Ok(content) = std::fs::read_to_string(&p) {
                    for line in content.lines() {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                            if v.get("kind").and_then(|k| k.as_str()) == Some("assistant") {
                                if let Some(text) = v.get("text").and_then(|t| t.as_str()) {
                                    if !text.trim().is_empty() {
                                        return Some(text.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    None
}

pub fn config_show(cfg: &Config) -> Result<()> {
    let s = toml::to_string_pretty(cfg)?;
    println!("{s}");
    Ok(())
}

/// Print the permission rules and every warning they produced.
///
/// A rule that does not do what its author expected is the failure mode this
/// feature has to make diagnosable, so the warnings are reported here as well
/// as at startup.
fn report_permissions(cfg: &Config) {
    let ruleset = crate::permissions::Ruleset::from_config(&cfg.permissions);
    println!(
        "[doctor] permissions     : {} deny, {} allow, default_mode = {}",
        ruleset.deny_len(),
        ruleset.allow_len(),
        ruleset.default_mode(),
    );
    for warning in ruleset.warnings() {
        println!("[doctor]   warning: {warning}");
    }
}

/// The `doctor` clipboard lines: the route a copied selection takes and, for
/// the OSC 52 route, what has to hold before the sequence actually arrives.
/// Pure, so the wording is pinned by tests rather than by a terminal. It
/// never reports a failure — a route with unmet prerequisites is not a broken
/// configuration, and the `[clip]` line already names its route per copy.
fn clipboard_report(copy_command: &str, in_tmux: bool) -> Vec<String> {
    let cmd = copy_command.trim();
    if !cmd.is_empty() {
        return vec![format!(
            "[doctor] clipboard route  : {cmd} ([ui] copy_command) — the [clip] line reports its exit status"
        )];
    }
    let mut lines = vec![String::from(
        "[doctor] clipboard route  : osc52 (set [ui] copy_command to override)",
    )];
    if in_tmux {
        lines.push(
            "[doctor] clipboard tmux   : both forms are sent — `set -g allow-passthrough on` delivers the wrapped form, `set -g set-clipboard on` delivers the bare form (tmux re-emits it when it sees an `Ms` capability for the outer terminal); until one is set, a paste comes up empty"
                .to_string(),
        );
    } else {
        lines.push(
            "[doctor] clipboard note   : the [clip] line confirms the send, not the arrival — a terminal that ignores OSC 52 looks exactly like a success; set [ui] copy_command if a paste comes up empty"
                .to_string(),
        );
    }
    lines
}

/// Open the highest-priority layer — the project file when there is one, since
/// that is the file an edit in this directory is meant to change.
pub fn config_edit(source: &ConfigSource) -> Result<()> {
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
    let status = std::process::Command::new(editor)
        .arg(source.path())
        .status()?;
    if !status.success() {
        return Err(AppError::Other("editor exited with non-zero status".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::registry::RegistryEntry;
    use crate::ipc::server::IpcServer;
    use crate::ipc::{IpcMessage, TurnOutcome};
    use chrono::Utc;
    use std::path::PathBuf;
    use tempfile::TempDir;

    #[test]
    fn a_replaced_binary_is_started_from_the_running_image() {
        let here = std::env::current_exe().unwrap();
        assert_eq!(startable(here.clone()), here);
        let mut gone = here.into_os_string();
        gone.push(" (deleted)");
        let instead = startable(PathBuf::from(gone));
        assert_eq!(instead, PathBuf::from("/proc/self/exe"));
        assert!(instead.exists());
    }

    /// Start a shell script in the place of agent-cli: its stdin is the link,
    /// its directory is `dir`.
    async fn start_script(dir: &Path, script: &str, limit: Duration) -> Result<SubAgent> {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("stub.sh");
        std::fs::write(
            &path,
            format!("#!/bin/sh\ncd {}\n{script}\n", dir.display()),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let args = RunArgs {
            name: Some("sub-1".into()),
            ..RunArgs::default()
        };
        let config = [PathBuf::from("/base.toml"), PathBuf::from("/top.toml")];
        loop {
            let ancestors = [AgentId("agent-MAIN".into())];
            match start_sub_agent_with(&path, limit, &config, &args, &ancestors).await {
                // Only the fixture is racy: another test's fork may still hold
                // the file open for writing.
                Err(e) if e.to_string().contains("Text file busy") => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                other => return other,
            }
        }
    }

    const LONG: Duration = Duration::from_secs(20);

    #[tokio::test]
    async fn a_sub_agent_is_started_on_the_link_and_ends_with_it() {
        let dir = TempDir::new().unwrap();
        let script = r#"echo "$* / $AGENT_CLI_ANCESTORS" > args
echo '{"kind":"hello","protocol":1,"id":"agent-SUB","pid":'$$',"model":"m"}' >&0
exec cat > received"#;
        let mut sub = start_script(dir.path(), script, LONG).await.unwrap();
        assert_eq!((sub.id.as_str(), sub.model.as_str()), ("agent-SUB", "m"));
        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert_eq!(
            args.trim(),
            "--config /base.toml --config /top.toml serve --sub-agent --name sub-1 / agent-MAIN"
        );
        sub.to_sub.send(ToSub::Cancel { job: 3 }).unwrap();
        // Nothing but the link holds the process: `cat` ends at its end.
        drop(sub.to_sub);
        assert!(crate::hand_over::testing::gone(sub.pid).await);
        assert_eq!(sub.from_sub.recv().await, None);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("received")).unwrap(),
            "{\"kind\":\"cancel\",\"job\":3}\n"
        );
    }

    #[tokio::test]
    async fn a_sub_agent_that_does_not_start_says_why() {
        for (script, expected) in [
            (
                r#"echo '{"kind":"start_failed","message":"no API key"}' >&0"#,
                "no API key",
            ),
            ("exit 2", "the sub-agent ended before it was ready"),
            (
                r#"echo '{"kind":"hello","protocol":99,"id":"a","pid":1,"model":"m"}' >&0; cat"#,
                "agent-cli was replaced; restart it",
            ),
        ] {
            let dir = TempDir::new().unwrap();
            let started = start_script(dir.path(), script, LONG).await;
            assert_eq!(started.err().unwrap().to_string(), expected);
        }
    }

    #[tokio::test]
    async fn a_sub_agent_that_never_reports_is_given_up_and_ends() {
        let dir = TempDir::new().unwrap();
        let limit = Duration::from_millis(500);
        let started = start_script(dir.path(), "echo $$ > pid; exec cat", limit).await;
        assert!(started.err().unwrap().to_string().contains("not ready"));
        let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
        assert!(crate::hand_over::testing::gone(pid.trim().parse().unwrap()).await);
    }

    #[test]
    fn the_clipboard_report_names_the_command_route_when_one_is_set() {
        let lines = clipboard_report("  wl-copy  ", true);
        assert_eq!(
            lines.len(),
            1,
            "a command route needs no tmux lines: {lines:?}"
        );
        assert!(lines[0].contains("wl-copy"), "{lines:?}");
        assert!(lines[0].contains("copy_command"), "{lines:?}");
        assert!(lines[0].contains("exit status"), "{lines:?}");
    }

    #[test]
    fn the_clipboard_report_inside_tmux_names_both_settings() {
        let lines = clipboard_report("", true);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("osc52"), "{lines:?}");
        assert!(lines[1].contains("allow-passthrough"), "{lines:?}");
        assert!(lines[1].contains("set-clipboard"), "{lines:?}");
        assert!(lines[1].contains("Ms"), "{lines:?}");
    }

    #[test]
    fn the_clipboard_report_outside_tmux_says_the_send_is_not_the_arrival() {
        let lines = clipboard_report("", false);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[1].contains("confirms the send, not the arrival"),
            "{lines:?}"
        );
        assert!(lines[1].contains("copy_command"), "{lines:?}");
    }

    fn entry_with_group(name: &str, group: Option<&str>) -> RegistryEntry {
        RegistryEntry {
            id: AgentId::new(),
            name: Some(name.into()),
            group: group.map(|g| crate::id::GroupId(g.into())),
            pid: 1,
            started_at: Utc::now(),
            provider: "mock".into(),
            model: "mock".into(),
            socket: PathBuf::from("/tmp/x.sock"),
            persona: None,
            ancestors: Vec::new(),
            turn: None,
        }
    }

    #[test]
    fn aggregate_groups_buckets_and_orders() {
        let entries = vec![
            entry_with_group("a", Some("team")),
            entry_with_group("b", None),
            entry_with_group("c", Some("team")),
            entry_with_group("d", Some("alpha")),
        ];
        let out = aggregate_groups(entries);
        // grouped buckets sorted by id first (alpha, team), ungrouped last.
        assert_eq!(out.len(), 3);
        assert_eq!(
            out[0].group.as_ref().map(|g| g.to_string()),
            Some("alpha".into())
        );
        assert_eq!(out[0].members.len(), 1);
        assert_eq!(
            out[1].group.as_ref().map(|g| g.to_string()),
            Some("team".into())
        );
        assert_eq!(out[1].members.len(), 2);
        assert!(out[2].group.is_none());
        assert_eq!(out[2].members.len(), 1);
    }

    /// Write a registry entry JSON file manually (without RegistryHandle, so it
    /// is not cleaned up by Drop when the setup function returns).
    fn write_registry_entry(dir: &Path, entry: &RegistryEntry) {
        let meta_path = dir.join(format!("{}.json", entry.id.as_str()));
        let raw = serde_json::to_vec_pretty(entry).unwrap();
        std::fs::write(&meta_path, raw).unwrap();
    }

    /// Create a mock peer that receives a Prompt and sends a PromptReply
    /// back to the specified reply_to socket.
    async fn setup_mock_peer(
        registry_dir: &Path,
        name: &str,
        reply_text: &str,
        outcome: Option<TurnOutcome>,
    ) -> RegistryEntry {
        let id = AgentId::new();
        let socket_path = registry_dir.join(format!("{}.sock", id.as_str()));
        let mut server = IpcServer::bind(socket_path.clone()).await.unwrap();
        let mut rx = server.take_rx().unwrap();

        let reply_text = reply_text.to_string();
        tokio::spawn(async move {
            let _server = server;
            if let Some(IpcMessage::Prompt {
                reply_to: Some(reply_socket),
                ..
            }) = rx.recv().await
            {
                let reply = IpcMessage::PromptReply {
                    from: AgentId::new(),
                    text: reply_text,
                    outcome,
                };
                let _ = client::send(&reply_socket, &reply).await;
            }
        });

        let entry = RegistryEntry {
            id: id.clone(),
            name: Some(name.into()),
            group: None,
            pid: std::process::id(),
            started_at: Utc::now(),
            provider: "mock".into(),
            model: "mock".into(),
            socket: socket_path,
            persona: None,
            ancestors: Vec::new(),
            turn: None,
        };
        write_registry_entry(registry_dir, &entry);
        entry
    }

    #[tokio::test]
    async fn ask_and_receive_with_mock_peer() {
        let dir = TempDir::new().unwrap();
        let registry_dir = dir.path().to_path_buf();
        std::fs::create_dir_all(&registry_dir).unwrap();

        let _entry = setup_mock_peer(&registry_dir, "mock-ask-peer", "HELLO from mock", None).await;

        // Build a minimal config pointing to the temp registry dir
        let cfg: Config = toml::from_str(&format!(
            r#"[provider]
kind = "ollama"

[provider.ollama]
model = "test"

[runtime]
registry_dir = {:?}
"#,
            registry_dir.display().to_string()
        ))
        .unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            ask_and_receive(&cfg, "mock-ask-peer", "Reply with HELLO", 30),
        )
        .await
        .expect("ask_and_receive timeout");

        assert!(
            result.is_ok(),
            "ask_and_receive should succeed: {:?}",
            result.err()
        );
        assert_eq!(result.unwrap(), "HELLO from mock");
    }

    /// The reply to a failed turn makes `agent-cli ask` fail with its text.
    #[tokio::test]
    async fn an_ask_whose_turn_failed_is_an_error() {
        let dir = TempDir::new().unwrap();
        let outcome = TurnOutcome::Failed {
            message: "401".into(),
        };
        setup_mock_peer(dir.path(), "broken", "the turn failed: 401", Some(outcome)).await;
        let cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = \"ollama\"\n[runtime]\nregistry_dir = {:?}\n",
            dir.path().display().to_string()
        ))
        .unwrap();
        let err = ask_and_receive(&cfg, "broken", "hello", 30)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "the turn failed: 401");
    }

    #[tokio::test]
    async fn ask_and_receive_times_out() {
        let dir = TempDir::new().unwrap();
        let registry_dir = dir.path().to_path_buf();
        std::fs::create_dir_all(&registry_dir).unwrap();

        // Create a mock peer that does NOT send a reply
        let id = AgentId::new();
        let socket_path = registry_dir.join(format!("{}.sock", id.as_str()));
        let mut server = IpcServer::bind(socket_path.clone()).await.unwrap();
        let mut rx = server.take_rx().unwrap();
        tokio::spawn(async move {
            let _server = server;
            // Consume the message but don't reply
            let _ = rx.recv().await;
        });

        let entry = RegistryEntry {
            id: id.clone(),
            name: Some("silent-peer".into()),
            group: None,
            pid: std::process::id(),
            started_at: Utc::now(),
            provider: "mock".into(),
            model: "mock".into(),
            socket: socket_path,
            persona: None,
            ancestors: Vec::new(),
            turn: None,
        };
        write_registry_entry(&registry_dir, &entry);

        let cfg: Config = toml::from_str(&format!(
            r#"[provider]
kind = "ollama"

[provider.ollama]
model = "test"

[runtime]
registry_dir = {:?}
"#,
            registry_dir.display().to_string()
        ))
        .unwrap();

        // Use a 1-second timeout — should time out
        let result = ask_and_receive(&cfg, "silent-peer", "hello", 1).await;

        assert!(result.is_err(), "ask_and_receive should time out");
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("timed out"),
            "error should mention timeout, got: {}",
            err
        );
    }

    #[tokio::test]
    async fn ask_and_receive_peer_not_found() {
        let dir = TempDir::new().unwrap();
        let registry_dir = dir.path().to_path_buf();
        std::fs::create_dir_all(&registry_dir).unwrap();

        let cfg: Config = toml::from_str(&format!(
            r#"[provider]
kind = "ollama"

[provider.ollama]
model = "test"

[runtime]
registry_dir = {:?}
"#,
            registry_dir.display().to_string()
        ))
        .unwrap();

        let result = ask_and_receive(&cfg, "nonexistent-peer", "hello", 5).await;
        assert!(result.is_err(), "should error for non-existent peer");
        assert!(
            result.unwrap_err().to_string().contains("not found"),
            "error should mention peer not found"
        );
    }
}
