//! `agent-cli selftest`: exercise the provider, a tool, IPC and a child agent.

use std::time::Duration;

use super::print_provider_error;
use crate::ai;
use crate::config::{Config, ConfigSource};
use crate::error::{AppError, Result};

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
    cfg.apply_codex_wire_defaults();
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
