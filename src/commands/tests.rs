use super::doctor::clipboard_report;
use super::launch::{start_sub_agent_with, startable};
use super::peers::{aggregate_groups, ask_and_receive};
use super::*;
use crate::cli::RunArgs;
use crate::id::AgentId;
use crate::ipc::link::{ToSub, PROTOCOL};
use crate::ipc::registry::RegistryEntry;
use crate::ipc::server::IpcServer;
use crate::ipc::{client, IpcMessage, TurnOutcome};
use chrono::Utc;
use std::path::{Path, PathBuf};
use std::time::Duration;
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
echo '{"kind":"hello","protocol":PROTOCOL,"id":"agent-SUB","pid":'$$',"model":"m"}' >&0
exec cat > received"#
        .replace("PROTOCOL", &PROTOCOL.to_string());
    let mut sub = start_script(dir.path(), &script, LONG).await.unwrap();
    assert_eq!((sub.id.as_str(), sub.model.as_str()), ("agent-SUB", "m"));
    let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
    assert_eq!(
        args.trim(),
        "--config /base.toml --config /top.toml serve --sub-agent --name sub-1 / agent-MAIN"
    );
    sub.to_sub.send(ToSub::Cancel { job: 3 }).unwrap();
    // Nothing but the link holds the process: `cat` ends at its end.
    drop(sub.to_sub);
    assert!(crate::ipc::registry::testing::gone(sub.pid).await);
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
    assert!(crate::ipc::registry::testing::gone(pid.trim().parse().unwrap()).await);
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
                cut_off: Vec::new(),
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
