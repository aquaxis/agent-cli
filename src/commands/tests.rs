use super::doctor::{api_key_verdict, provider_kind_verdict, Verdict};
use super::doctor::{clipboard_report, logo_animation_report, logo_theme_report};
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
fn the_logo_theme_report_names_the_theme_or_the_default_with_the_reason() {
    assert_eq!(
        logo_theme_report("ember"),
        ["[doctor] logo theme       : ember"]
    );
    let lines = logo_theme_report("gold");
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].starts_with("[doctor] logo theme       : ocean ("),
        "{}",
        lines[0]
    );
    assert!(lines[0].contains("[ui] logo_theme \"gold\" is not one of ocean, ember or matrix"));
}

#[test]
fn the_logo_animation_report_names_the_style_or_the_default_with_the_reason() {
    assert_eq!(
        logo_animation_report("sweep"),
        ["[doctor] logo animation   : sweep"]
    );
    assert_eq!(
        logo_animation_report("none"),
        ["[doctor] logo animation   : none"]
    );
    let lines = logo_animation_report("sparkle");
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].starts_with("[doctor] logo animation   : decode ("),
        "{}",
        lines[0]
    );
    assert!(lines[0].contains(
        "[ui] logo_animation \"sparkle\" is not one of decode, sweep, glitch, flow, random, none"
    ));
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

// ── the rows of `agent-cli providers` ─────────────────────────────────────

/// A configuration of `text` below `[provider]`, as a file would load it.
fn providers_cfg(text: &str) -> Config {
    toml::from_str(&format!("[provider]\nkind = \"claude\"\n{text}")).unwrap()
}

/// The rows of `providers` that the name is named in, without the leading
/// `  - name` column: what the columns after it say, from `model=` on.
fn row_for(cfg: &Config, name: &str) -> String {
    let rows = provider_rows(cfg);
    let row = rows
        .iter()
        .find(|row| row[4..].split_whitespace().next() == Some(name))
        .unwrap_or_else(|| panic!("no row for {name}: {rows:?}"));
    let at = row
        .find("model=")
        .unwrap_or_else(|| panic!("no model column: {row}"));
    row[at..].to_string()
}

#[test]
fn the_rows_of_the_known_kinds_keep_their_shape() {
    // Empty of a configuration: the built-in kinds alone, in the order of
    // `ai::SUPPORTED`, each in the column shape it has always had.
    let cfg = providers_cfg("");
    let rows = provider_rows(&cfg);
    let names: Vec<&str> = rows
        .iter()
        .map(|row| row[4..].split_whitespace().next().unwrap())
        .collect();
    let kinds: Vec<&str> = ai::SUPPORTED.to_vec();
    assert_eq!(names, kinds, "the listed kinds, in the order of SUPPORTED");
    // Two faces of the shape, chosen so the branch decides: one kind whose
    // section is absent, one that answers without a section at all.
    assert_eq!(
        row_for(&cfg, "codex"),
        "model=-                    no config"
    );
    assert_eq!(
        row_for(&cfg, "ollama"),
        "model=-                    no config"
    );

    // A section that is read: its model is shown, its key status names the
    // variable.
    let cfg =
        providers_cfg("[provider.codex]\nmodel = \"my-gpt\"\napi_key_env = \"CODEX_KEY_ENV\"\n");
    assert_eq!(
        row_for(&cfg, "codex"),
        "model=my-gpt               env CODEX_KEY_ENV: NOT set"
    );
}

/// A configuration of the table's kind `kind`: the `text` below the section of
/// its kind, as a file would load it.
fn table_cfg(kind: &str, more: &str) -> Config {
    providers_cfg(&format!("[provider.{kind}]\n{more}"))
}

#[test]
fn the_rows_of_the_table_kinds_without_a_section_keep_their_text() {
    // A kind of the table with no section of the file: the table alone names
    // no section, and the word of the row for it is the one it has always had.
    let cfg = providers_cfg("");
    for kind in ["strata", "maya", "llama.cpp"] {
        assert_eq!(row_for(&cfg, kind), "model=-                    no config");
    }
    // coralbricks' variable is the table's own, so its row asks it with no
    // section of the file as with one: what the environment says of it.
    std::env::set_var("CORALBRICKS_API_KEY", "table-key");
    assert_eq!(
        row_for(&providers_cfg(""), "coralbricks"),
        "model=-                    env CORALBRICKS_API_KEY: set"
    );
    std::env::remove_var("CORALBRICKS_API_KEY");
    assert_eq!(
        row_for(&cfg, "coralbricks"),
        "model=-                    env CORALBRICKS_API_KEY: NOT set"
    );
}

#[test]
fn the_rows_of_the_table_kinds_ask_their_section() {
    const VAR: &str = "AGENT_CLI_PROVIDERS_TABLE_KIND_KEY";
    std::env::set_var(VAR, "k");
    // The variable a section names is asked the way any configured provider's
    // is: set here, under the name of the kind the section belongs to.
    let cfg = table_cfg(
        "strata",
        &format!("model = \"s\"\napi_key_env = \"{VAR}\"\n"),
    );
    assert_eq!(
        row_for(&cfg, "strata"),
        format!("model=s                    env {VAR}: set")
    );
    // A blank in it counts as not set, for strata as for the rest of the wire.
    std::env::set_var(VAR, "  ");
    let cfg = table_cfg(
        "strata",
        &format!("model = \"s\"\napi_key_env = \"{VAR}\"\n"),
    );
    assert_eq!(
        row_for(&cfg, "strata"),
        format!("model=s                    env {VAR}: NOT set")
    );
    // A section that names no variable is a keyless one, in the words the rows
    // have always had.
    assert_eq!(
        row_for(&table_cfg("strata", "model = \"s\"\n"), "strata"),
        "model=s                    no api_key_env configured (keyless)"
    );
    assert_eq!(
        row_for(&table_cfg("maya", "model = \"s\"\n"), "maya"),
        "model=s                    no api_key_env configured (keyless)"
    );
    // llama.cpp's section describes a server: where it names no variable the
    // row keeps the word for the server the connection is — the variable is
    // read only of a build that asks for a key.
    assert_eq!(
        row_for(&table_cfg("\"llama.cpp\"", "model = \"d\"\n"), "llama.cpp"),
        "model=d                    local server"
    );
    // And coralbricks' section names its own: the row asks that one.
    std::env::set_var(VAR, "c-key");
    let cfg = table_cfg(
        "coralbricks",
        &format!("model = \"c\"\napi_key_env = \"{VAR}\"\n"),
    );
    assert_eq!(
        row_for(&cfg, "coralbricks"),
        format!("model=c                    env {VAR}: set")
    );
    std::env::remove_var(VAR);
}

#[test]
fn a_blank_variable_of_the_llamacpp_section_is_not_set_in_its_row() {
    // The one change of the rows: the state of a variable of the four is
    // decided the way a configured provider's is, so a blank value in
    // llama.cpp's counts as not set too, where it used to be taken as it was.
    // A blank key must not become a request with an empty bearer, which is
    // what the row now asks about through `env_status`.
    const VAR: &str = "AGENT_CLI_PROVIDERS_LLAMACPP_BLANK_KEY";
    std::env::set_var(VAR, "  ");
    let cfg = table_cfg(
        "\"llama.cpp\"",
        &format!("model = \"d\"\napi_key_env = \"{VAR}\"\n"),
    );
    assert_eq!(
        row_for(&cfg, "llama.cpp"),
        format!("model=d                    env {VAR}: NOT set")
    );
    // And a value in the variable is the key, as a configured provider's is.
    std::env::set_var(VAR, "llama-key");
    let cfg = table_cfg(
        "\"llama.cpp\"",
        &format!("model = \"d\"\napi_key_env = \"{VAR}\"\n"),
    );
    assert_eq!(
        row_for(&cfg, "llama.cpp"),
        format!("model=d                    env {VAR}: set")
    );
    std::env::remove_var(VAR);
}

#[test]
fn the_rows_of_the_configured_sections_follow_the_known_kinds() {
    let cfg = providers_cfg(
        "[provider.acme]\nmodel = \"some-model\"\nbase_url = \"https://example.invalid/v1\"\napi = \"openai\"\n\n[provider.zed]\nmodel = \"m2\"\nbase_url = \"https://example.invalid/v1\"\napi = \"anthropic\"\n",
    );
    let rows = provider_rows(&cfg);
    // In name order, after the built-ins, in the same column shape.
    let configured: Vec<String> = rows
        .iter()
        .skip(ai::SUPPORTED.len())
        .map(|row| row[4..].split_whitespace().next().unwrap().to_string())
        .collect();
    assert_eq!(configured, ["acme", "zed"], "each section, in name order");
    assert_eq!(
        row_for(&cfg, "acme"),
        "model=some-model           no api_key_env configured (keyless)"
    );
    assert_eq!(
        row_for(&cfg, "zed"),
        "model=m2                   needs api_key_env (anthropic wire)"
    );
}

#[test]
fn a_configured_section_with_a_variable_names_its_state() {
    const VAR: &str = "AGENT_CLI_PROVIDERS_ROW_KEY";
    std::env::remove_var(VAR);
    // A configured provider's variable is asked the way `api_key_from_env`
    // asks every kind: whether the value is taken as it is is decided for the
    // kind the configuration selects, and `claude` — the kind these rows are
    // asked under — takes it as it is. The unset `VAR` is a not-set status.
    let cfg = providers_cfg(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"https://example.invalid/v1\"\napi = \"openai\"\napi_key_env = \"AGENT_CLI_PROVIDERS_ROW_KEY\"\n",
    );
    assert_eq!(
        row_for(&cfg, "acme"),
        "model=m                    env AGENT_CLI_PROVIDERS_ROW_KEY: NOT set"
    );
    std::env::set_var(VAR, "acme-key");
    assert_eq!(
        row_for(&cfg, "acme"),
        "model=m                    env AGENT_CLI_PROVIDERS_ROW_KEY: set"
    );
    // The blank-counts-as-unset rule of the codex wire reaches the rows too,
    // for the kind it belongs to.
    std::env::set_var(VAR, "  ");
    let cfg = providers_cfg(
        "[provider.codex]\nmodel = \"m\"\napi_key_env = \"AGENT_CLI_PROVIDERS_ROW_KEY\"\n",
    );
    assert_eq!(
        row_for(&cfg, "codex"),
        "model=m                    env AGENT_CLI_PROVIDERS_ROW_KEY: NOT set"
    );
    std::env::remove_var(VAR);
}

#[test]
fn a_misread_section_prints_its_error_as_the_status() {
    // The key of the wrong type is told in the status column, under the name
    // of the section, and the row is listed all the same.
    let cfg = providers_cfg(
        "[provider.acme]\nmodel = 3\nbase_url = \"https://example.invalid/v1\"\napi = \"openai\"\n",
    );
    let rows = provider_rows(&cfg);
    let row = rows
        .iter()
        .find(|row| row[4..].split_whitespace().next() == Some("acme"))
        .unwrap_or_else(|| panic!("no row for acme: {rows:?}"));
    assert!(
        row.contains(" model=- "),
        "a broken section shows no model: {row}"
    );
    // The whole error of the load is the status: it names the key that is of
    // the wrong type, which is what the file's reader has to be told.
    assert!(row.contains("3"), "{row}");
    assert!(row.contains("string"), "{row}");
    assert!(row.contains("model"), "{row}");
    // The rows of the known kinds are not touched by a broken section.
    assert_eq!(
        row_for(&providers_cfg(""), "ollama"),
        "model=-                    no config"
    );
}

#[test]
fn a_blank_variable_of_a_configured_section_is_never_set() {
    // The blank value of a configured section's variable is a blank key on
    // both wires, whatever kind the configuration selects: the section is the
    // authentication it sends, and a blank is no key. The rule must not
    // follow the selected kind, or a `claude-cli` selected beside the section
    // would report a blank as a key in hand.
    const VAR: &str = "AGENT_CLI_PROVIDERS_BLANK_ROW_KEY";
    for (at, blank) in ["   ", "", " \t "].into_iter().enumerate() {
        let var = format!("{VAR}_{at}");
        std::env::set_var(&var, blank);
        for kind in ["claude-cli", "coralbricks", "claude"] {
            for api in ["anthropic", "openai"] {
                let text = format!(
                    "[provider.acme]\nmodel = \"m\"\nbase_url = \"https://example.invalid/v1\"\napi = \"{api}\"\napi_key_env = \"{var}\"\n"
                );
                let mut cfg = providers_cfg(&text);
                cfg.apply_overrides(Some(kind), None);
                assert_eq!(
                    row_for(&cfg, "acme"),
                    format!("model=m                    env {var}: NOT set"),
                    "{kind} with api = \"{api}\" and the value {blank:?}: a blank is no key"
                );
            }
        }
    }
    std::env::remove_var(VAR);
}

#[test]
fn a_configured_section_reports_set_and_not_set_by_its_own_variable() {
    // An unset variable is not set; a value in it is set — on both wires, and
    // under a kind whose own rule differs from the section's.
    const VAR: &str = "AGENT_CLI_PROVIDERS_ROW_STATE_KEY";
    std::env::remove_var(VAR);
    let section = format!(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"https://example.invalid/v1\"\napi = \"anthropic\"\napi_key_env = \"{VAR}\"\n"
    );
    let mut cfg = providers_cfg(&section);
    cfg.apply_overrides(Some("coralbricks"), None);
    assert_eq!(
        row_for(&cfg, "acme"),
        format!("model=m                    env {VAR}: NOT set")
    );
    std::env::set_var(VAR, "acme-key");
    let mut cfg = providers_cfg(&section);
    cfg.apply_overrides(Some("coralbricks"), None);
    assert_eq!(
        row_for(&cfg, "acme"),
        format!("model=m                    env {VAR}: set")
    );
    std::env::remove_var(VAR);
}

#[test]
fn the_rows_of_the_known_kinds_keep_their_blank_counting() {
    // The blank-counts-as-unset rule of the codex wire stays where it belongs:
    // the row of the selected kind follows the kind.
    const VAR: &str = "AGENT_CLI_PROVIDERS_KNOWN_BLANK_KEY";
    std::env::set_var(VAR, "  ");
    let cfg = providers_cfg(
        "[provider.codex]\nmodel = \"m\"\napi_key_env = \"AGENT_CLI_PROVIDERS_KNOWN_BLANK_KEY\"\n",
    );
    assert_eq!(
        row_for(&cfg, "codex"),
        "model=m                    env AGENT_CLI_PROVIDERS_KNOWN_BLANK_KEY: NOT set"
    );
    std::env::remove_var(VAR);
}

// ── the kind check of `agent-cli doctor` ──────────────────────────────────

/// What the kind check says about `kind`, selected the way `--provider`
/// selects it, and whether the check rates the run well.
fn kind_check(text: &str, kind: &str) -> (bool, String) {
    let mut cfg = providers_cfg(text);
    cfg.apply_overrides(Some(kind), None);
    match provider_kind_verdict(&cfg, kind) {
        Verdict::Ok => (true, String::new()),
        Verdict::Unknown(message) => (false, message),
    }
}

#[test]
fn the_kind_check_answers_ok_for_the_known_kinds_and_a_configured_one() {
    // Every kind of the table answers, as it always has.
    for kind in ai::SUPPORTED {
        assert!(kind_check("", kind).0, "{kind}");
    }
    // A provider of the user's own answers as well: the section alone decides.
    let section = "[provider.acme]\nmodel = \"some-model\"\nbase_url = \"https://example.invalid/v1\"\napi = \"openai\"\n";
    assert!(kind_check(section, "acme").0);
    assert!(kind_check(section, "acme").0, "asked a second time");
}

#[test]
fn the_kind_check_keeps_unknown_and_names_the_missing_section() {
    let (ok, message) = kind_check("", "zz");
    assert!(!ok);
    assert!(
        message.contains("unknown provider kind") && message.contains("[provider.zz]"),
        "{message}"
    );
    // A section without `api` is none of the program's business: the name
    // stays unknown, and the message says what a section of one's own needs.
    let (ok, message) = kind_check("[provider.hintless]\nmodel = \"m\"\n", "hintless");
    assert!(!ok);
    assert!(
        message.contains("unknown provider kind") && message.contains("[provider.hintless]"),
        "{message}"
    );
}

#[test]
fn the_kind_check_tells_a_broken_section_by_its_error() {
    // The key of the wrong type: the section is listed as a provider in the
    // file, so the error of the section is what the check reports, not
    // "unknown".
    let (ok, message) = kind_check(
        "[provider.acme]\nmodel = 3\nbase_url = \"https://example.invalid/v1\"\napi = \"openai\"\n",
        "acme",
    );
    assert!(!ok);
    assert!(message.contains("acme"), "{message}");
    // A section that was read but misses a key: the same.
    let (ok, message) = kind_check("[provider.acme]\napi = \"openai\"\n", "acme");
    assert!(!ok);
    assert!(
        message.contains("acme") && message.contains("model"),
        "{message}"
    );
    // A section whose wire is a word the program does not speak.
    let (ok, message) = kind_check(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"https://example.invalid/v1\"\napi = \"grpc\"\n",
        "acme",
    );
    assert!(!ok);
    assert!(message.contains("grpc"), "{message}");
}

// ── the api-key line of `agent-cli doctor` ────────────────────────────────

#[test]
fn the_kind_check_names_a_missing_api_key_env_of_an_anthropic_section() {
    // The check asks the section through `resolve_kind`, and an anthropic
    // section without `api_key_env` is refused there by key and section,
    // whatever the environment holds of the built-in kind's variable.
    std::env::set_var("ANTHROPIC_API_KEY", "builtin-key");
    let (ok, message) = kind_check(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"https://example.invalid/v1\"\napi = \"anthropic\"\n",
        "acme",
    );
    std::env::remove_var("ANTHROPIC_API_KEY");
    assert!(!ok, "a section without api_key_env builds no provider");
    assert!(
        message.contains("api_key_env") && message.contains("[provider.acme]"),
        "{message}"
    );
}

#[test]
fn the_kind_check_stays_ok_for_a_sound_anthropic_section() {
    // With the variable named and set, the section answers as before.
    let (ok, message) = kind_check(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"https://example.invalid/v1\"\napi = \"anthropic\"\napi_key_env = \"AGENT_CLI_DOCTOR_SECTION_SET_KEY\"\n",
        "acme",
    );
    assert!(ok, "{message}");
}

/// The api-key verdict of the configuration, with `kind` selected the way
/// `--provider` selects it: whether a variable the section names, which the
/// environment does not hold, is a failure of the check.
fn api_key_check(text: &str, kind: &str) -> bool {
    let mut cfg = providers_cfg(text);
    cfg.apply_overrides(Some(kind), None);
    api_key_verdict(&cfg, kind)
}

/// The section of `kind` naming `env` alone, with the model and address the
/// table fills; `more` are further lines of the section.
fn table_section(kind: &str, env: &str, more: &str) -> String {
    // llama.cpp's key carries a dot: it is written the way a file has to write
    // it, in quotes.
    let key = if kind == "llama.cpp" {
        format!("\"{kind}\"")
    } else {
        kind.to_string()
    };
    format!("[provider.{key}]\napi_key_env = \"{env}\"\n{more}")
}

#[test]
fn the_api_key_check_counts_a_blank_variable_of_the_table_kinds_as_not_set() {
    // The state the line prints is asked through `api_key_from_env`, the way
    // it is for a configured provider: a blank value is not set for each of
    // the four, llama.cpp now among the kinds whose blank is printed as NOT
    // set. The verdict decides by the resolved section: a written variable is
    // what the build asks of the environment, and it fails the check when the
    // environment cannot answer.
    const VAR: &str = "AGENT_CLI_DOCTOR_TABLE_BLANK_KEY";
    std::env::set_var(VAR, "  ");
    for kind in ["strata", "maya", "coralbricks", "llama.cpp"] {
        let section = table_section(kind, VAR, "");
        let mut cfg = providers_cfg(&section);
        cfg.apply_overrides(Some(kind), None);
        assert!(
            crate::config::api_key_from_env(kind, VAR).is_none(),
            "{kind}: the line prints NOT set for a blank value"
        );
        assert!(
            !api_key_verdict(&cfg, kind),
            "{kind}: written and blank, the check fails"
        );
    }
    std::env::remove_var(VAR);
}

#[test]
fn the_api_key_check_keeps_the_verdicts_of_the_kinds_it_asked_nothing_of() {
    // The CLI kinds carry their own authentication and the local servers take
    // no key: a written variable of theirs that is missing is reported by the
    // line and is no failure of the check, as it always has been.
    const VAR: &str = "AGENT_CLI_DOCTOR_LOCAL_KEY";
    std::env::remove_var(VAR);
    for kind in [
        "ollama",
        "opencode",
        "opencode-go",
        "claude-cli",
        "codex-cli",
    ] {
        let section = table_section(kind, VAR, "");
        assert!(
            api_key_check(&section, kind),
            "{kind}: a missing variable is no failure"
        );
    }
    // codex and claude ask their key of the environment; a missing one fails
    // the check, as it always has.
    for kind in ["claude", "codex"] {
        let section = table_section(kind, VAR, "");
        assert!(
            !api_key_check(&section, kind),
            "{kind}: a missing variable is the failure it was"
        );
    }
}

#[test]
fn the_api_key_check_fails_for_a_configured_providers_missing_variable() {
    // A provider of the user's own sends what its variable holds, on the
    // openai wire through the one written: unset, the build names the
    // variable, so the check fails and the line says NOT set. A blank value is
    // no key either, for the section is the authentication it sends.
    const VAR: &str = "AGENT_CLI_DOCTOR_CONFIGURED_KEY";
    std::env::remove_var(VAR);
    let section = format!(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"https://example.invalid/v1\"\napi = \"openai\"\napi_key_env = \"{VAR}\"\n"
    );
    assert!(
        !api_key_check(&section, "acme"),
        "unset, the check fails as the build does"
    );
    std::env::set_var(VAR, "  ");
    assert!(
        !api_key_check(&section, "acme"),
        "a blank value is no key for a section's authentication"
    );
    // And a value in it is the key: the check has nothing to refuse.
    std::env::set_var(VAR, "k");
    assert!(api_key_check(&section, "acme"));
    std::env::remove_var(VAR);
}

#[test]
fn the_api_key_check_stays_out_of_an_anthropic_section_that_names_no_variable() {
    // The build of such a section is refused naming the key and the section,
    // and the kind check is where that refusal is told: the api-key line asks
    // nothing, and the verdict it would be asked for stays well-defined — no
    // panic, and no failure of a check that has no variable to ask about.
    let mut cfg = providers_cfg(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"https://example.invalid/v1\"\napi = \"anthropic\"\n",
    );
    cfg.apply_overrides(Some("acme"), None);
    assert!(api_key_verdict(&cfg, "acme"));
    assert!(
        matches!(provider_kind_verdict(&cfg, "acme"), Verdict::Unknown(_)),
        "the kind check keeps telling the refusal"
    );
    // And a sound section, the variable set, is no failure here either.
    let var = "AGENT_CLI_DOCTOR_SOUND_SECTION_KEY";
    std::env::set_var(var, "section-key");
    let cfg = providers_cfg(
        "[provider.acme]\nmodel = \"m\"\nbase_url = \"https://example.invalid/v1\"\napi = \"anthropic\"\napi_key_env = \"AGENT_CLI_DOCTOR_SOUND_SECTION_KEY\"\n",
    );
    assert!(api_key_verdict(&cfg, "acme"));
    std::env::remove_var(var);
}
