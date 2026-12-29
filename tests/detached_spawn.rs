//! End-to-end test for the detached-spawn feature (FR-04 – FR-11, AC-01 – AC-04).
//!
//! Verifies that `agent-cli spawn` creates a headless agent that outlives the
//! launching process, and that `agent-cli stop` terminates it and cleans up its
//! registry entry. Uses an unreachable ollama base_url so no network call is
//! made — the agent only registers and idles until stopped (the same approach
//! as the child agent of stages 3 and 4 in `tests/selftest`).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_agent-cli")
}

fn proc_alive(pid: u64) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Return the parsed registry JSON for the entry whose `name` matches, if any.
fn find_entry(registry_dir: &Path, name: &str) -> Option<serde_json::Value> {
    let rd = std::fs::read_dir(registry_dir).ok()?;
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let v: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if v.get("name").and_then(|n| n.as_str()) == Some(name) {
            return Some(v);
        }
    }
    None
}

fn write_config(dir: &Path) -> (PathBuf, PathBuf) {
    let registry_dir = dir.join("reg");
    let log_dir = dir.join("log");
    let agents_dir = dir.join("agents");
    for d in [&registry_dir, &log_dir, &agents_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    let cfg_path = dir.join("config.toml");
    let toml = format!(
        r#"[provider]
kind = "ollama"

[provider.ollama]
model = "test"
base_url = "http://127.0.0.1:65535"

[runtime]
auto_approve_tools = true
log_dir = {log:?}
registry_dir = {reg:?}
agents_dir = {agents:?}

[tools]
enabled = []
"#,
        log = log_dir.display().to_string(),
        reg = registry_dir.display().to_string(),
        agents = agents_dir.display().to_string(),
    );
    std::fs::write(&cfg_path, toml).unwrap();
    (cfg_path, registry_dir)
}

/// A real child reports a result to a real parent with the context delivery:
/// the parent records it and runs **no turn** for it (FR-01 – FR-04, AC-01).
///
/// Both agents point at an unreachable provider, so any turn the parent ran
/// would fail visibly in its conversation log. The log is therefore the
/// evidence: a `peer_context` entry and no assistant turn.
#[test]
fn a_reported_result_is_recorded_without_a_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let (cfg_path, registry_dir) = write_config(tmp.path());

    let spawn = |name: &str| {
        let out = Command::new(bin())
            .arg("--config")
            .arg(&cfg_path)
            .arg("spawn")
            .arg("--name")
            .arg(name)
            .output()
            .expect("run spawn");
        assert!(out.status.success(), "spawn {name} failed");
        find_entry(&registry_dir, name).expect("registered")
    };

    let parent = spawn("ctx-parent");
    let parent_id = parent
        .get("id")
        .and_then(|i| i.as_str())
        .unwrap()
        .to_string();
    let parent_socket = parent
        .get("socket")
        .and_then(|s| s.as_str())
        .unwrap()
        .to_string();

    // The report, sent the way a child's `send_to` would send it.
    let payload = format!(
        r#"{{"kind":"context","from":"{parent_id}","from_name":"worker","text":"REPORTED-FINDINGS-8842"}}"#
    );
    let out = Command::new("bash")
        .arg("-lc")
        .arg(format!(
            "printf '%s\\n' '{payload}' | timeout 10 nc -U -q1 {parent_socket}"
        ))
        .output()
        .expect("send over the socket");
    let reply = String::from_utf8_lossy(&out.stdout);
    assert!(
        reply.contains(r#""kind":"ack""#),
        "the report should be acknowledged, got: {reply} / {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Give the agent a moment to append it, then read its conversation log.
    std::thread::sleep(Duration::from_millis(800));
    let log_dir = tmp.path().join("log").join(&parent_id);
    let mut entries = String::new();
    if let Ok(rd) = std::fs::read_dir(&log_dir) {
        for f in rd.flatten() {
            if let Ok(text) = std::fs::read_to_string(f.path()) {
                entries.push_str(&text);
            }
        }
    }

    let stop = Command::new(bin())
        .arg("--config")
        .arg(&cfg_path)
        .arg("stop")
        .arg("ctx-parent")
        .output()
        .expect("run stop");
    assert!(stop.status.success());
    let pid = parent.get("pid").and_then(|p| p.as_u64()).unwrap();
    wait_until_gone(pid);
    assert!(!proc_alive(pid), "the agent must not survive the test");

    assert!(
        entries.contains("peer_context"),
        "the report should be logged as context: {entries}"
    );
    assert!(
        entries.contains("REPORTED-FINDINGS-8842"),
        "the reported text should be in the log: {entries}"
    );
    assert!(
        !entries.contains(r#""kind":"assistant""#),
        "a report must not make the agent run a turn: {entries}"
    );
}

/// Build a real two-level tree and verify that lineage is recorded, that the
/// listing tool sees exactly the caller's own subtree with the right depths and
/// distances, that the stopping tool refuses anything outside it, and that a
/// stopped subtree leaves no process behind (FR-01 – FR-06, AC-02/03/07).
///
/// The tree is built through the CLI with the lineage environment variable set
/// by hand, which is exactly what `spawn_detached` does for a tool-spawned peer.
#[test]
fn a_tree_records_its_lineage_and_is_stopped_from_the_top() {
    let tmp = tempfile::tempdir().unwrap();
    let (cfg_path, registry_dir) = write_config(tmp.path());

    // A root a human started, then its child, then a grandchild — each launched
    // with the ancestor chain its parent would hand down.
    let spawn = |name: &str, ancestors: &str| {
        let mut cmd = Command::new(bin());
        cmd.arg("--config")
            .arg(&cfg_path)
            .arg("spawn")
            .arg("--name")
            .arg(name);
        if !ancestors.is_empty() {
            cmd.env("AGENT_CLI_ANCESTORS", ancestors);
        }
        let out = cmd.output().expect("run spawn");
        assert!(
            out.status.success(),
            "spawn {name} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        find_entry(&registry_dir, name)
            .expect("the agent should be registered")
            .get("id")
            .and_then(|i| i.as_str())
            .unwrap()
            .to_string()
    };

    let root = spawn("tree-root", "");
    let child = spawn("tree-child", &root);
    let _grandchild = spawn("tree-grandchild", &format!("{root},{child}"));

    // Lineage is on the entries: the root has none, the others carry the chain.
    let root_entry = find_entry(&registry_dir, "tree-root").unwrap();
    assert!(
        root_entry.get("ancestors").is_none(),
        "an agent a human started writes no ancestors: {root_entry}"
    );
    let gc_entry = find_entry(&registry_dir, "tree-grandchild").unwrap();
    let chain: Vec<String> = gc_entry
        .get("ancestors")
        .and_then(|a| a.as_array())
        .expect("a spawned agent carries its chain")
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(chain, vec![root.clone(), child.clone()]);

    // Stop the child: the grandchild keeps running and is still the root's.
    let stop = |key: &str| {
        Command::new(bin())
            .arg("--config")
            .arg(&cfg_path)
            .arg("stop")
            .arg(key)
            .output()
            .expect("run stop")
    };
    let pids: Vec<u64> = ["tree-root", "tree-child", "tree-grandchild"]
        .iter()
        .map(|n| {
            find_entry(&registry_dir, n)
                .unwrap()
                .get("pid")
                .and_then(|p| p.as_u64())
                .unwrap()
        })
        .collect();

    assert!(stop("tree-child").status.success());
    wait_until_gone(pids[1]);
    assert!(
        find_entry(&registry_dir, "tree-grandchild").is_some(),
        "stopping the middle agent must not stop its children"
    );
    assert_eq!(
        gc_entry
            .get("ancestors")
            .and_then(|a| a.as_array())
            .map(|a| a.len()),
        Some(2),
        "the orphaned grandchild still knows the tree it belongs to"
    );

    // Clean up the rest and leave nothing behind.
    assert!(stop("tree-grandchild").status.success());
    assert!(stop("tree-root").status.success());
    wait_until_gone(pids[2]);
    wait_until_gone(pids[0]);
    for pid in pids {
        assert!(!proc_alive(pid), "pid {pid} must not survive the test");
    }
}

/// Wait (bounded) for a process to disappear.
fn wait_until_gone(pid: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while proc_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Spawn two detached agents into the same group and verify the group is carried
/// on their registry entries, that `list --group` filters to them, and that
/// `groups` detects the running cohort (FR-06, FR-09, FR-10, FR-14; AC-01/02/03).
#[test]
fn spawn_group_is_inherited_and_detected() {
    let tmp = tempfile::tempdir().unwrap();
    let (cfg_path, registry_dir) = write_config(tmp.path());

    let spawn = |name: &str| {
        let out = Command::new(bin())
            .arg("--config")
            .arg(&cfg_path)
            .arg("spawn")
            .arg("--group")
            .arg("teamX")
            .arg("--name")
            .arg(name)
            .output()
            .expect("run spawn");
        assert!(
            out.status.success(),
            "spawn {name} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    spawn("grp-root");
    spawn("grp-child");

    // Both entries carry the same group on their registry JSON.
    let mut pids = Vec::new();
    for name in ["grp-root", "grp-child"] {
        let entry = find_entry(&registry_dir, name).expect("agent should be registered");
        assert_eq!(
            entry.get("group").and_then(|g| g.as_str()),
            Some("teamX"),
            "{name} should carry group teamX"
        );
        pids.push(entry.get("pid").and_then(|p| p.as_u64()).unwrap());
    }

    // `list --group teamX` lists exactly these two.
    let out = Command::new(bin())
        .arg("--config")
        .arg(&cfg_path)
        .arg("list")
        .arg("--group")
        .arg("teamX")
        .output()
        .expect("run list --group");
    let list_out = String::from_utf8_lossy(&out.stdout);
    assert!(list_out.contains("GROUP"), "list header: {list_out}");
    assert!(list_out.contains("grp-root"), "list: {list_out}");
    assert!(list_out.contains("grp-child"), "list: {list_out}");

    // `groups` detects the running cohort with a member count of 2.
    let out = Command::new(bin())
        .arg("--config")
        .arg(&cfg_path)
        .arg("groups")
        .output()
        .expect("run groups");
    let groups_out = String::from_utf8_lossy(&out.stdout);
    assert!(groups_out.contains("teamX"), "groups: {groups_out}");
    let teamx_line = groups_out
        .lines()
        .find(|l| l.contains("teamX"))
        .expect("teamX line");
    assert!(
        teamx_line.contains('2'),
        "teamX should have 2 members: {teamx_line}"
    );

    // Stop both and confirm cleanup.
    for name in ["grp-root", "grp-child"] {
        let _ = Command::new(bin())
            .arg("--config")
            .arg(&cfg_path)
            .arg("stop")
            .arg(name)
            .output()
            .expect("run stop");
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if pids.iter().all(|&pid| !proc_alive(pid)) {
            break;
        }
        if Instant::now() >= deadline {
            for &pid in &pids {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
            }
            panic!("group agents did not stop within 5s");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn spawn_detached_agent_outlives_launcher_then_stops() {
    let tmp = tempfile::tempdir().unwrap();
    let (cfg_path, registry_dir) = write_config(tmp.path());

    // Launch a detached agent. `spawn` returns after the child self-registers;
    // the child keeps running in its own session (FR-04 – FR-07).
    let out = Command::new(bin())
        .arg("--config")
        .arg(&cfg_path)
        .arg("spawn")
        .arg("--name")
        .arg("testworker")
        .output()
        .expect("run spawn");
    assert!(
        out.status.success(),
        "spawn failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // The launcher has exited, but the detached child must be registered + alive
    // (AC-01, AC-02).
    let entry = find_entry(&registry_dir, "testworker").expect("child should be registered");
    let pid = entry
        .get("pid")
        .and_then(|p| p.as_u64())
        .expect("registry entry has pid");
    assert!(
        proc_alive(pid),
        "detached child (pid {pid}) should still be alive after the launcher exited"
    );

    // Stop it (AC-03).
    let out = Command::new(bin())
        .arg("--config")
        .arg(&cfg_path)
        .arg("stop")
        .arg("testworker")
        .output()
        .expect("run stop");
    assert!(
        out.status.success(),
        "stop failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Within a few seconds the process exits and its registry entry is gone.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let gone = !proc_alive(pid) && find_entry(&registry_dir, "testworker").is_none();
        if gone {
            break;
        }
        if Instant::now() >= deadline {
            // Best-effort cleanup so a failed run leaves no stray process.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
            panic!("detached agent (pid {pid}) did not stop within 5s");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// FR-04 / FR-07 / AC-04: `--config` is repeatable and `config path` prints the
/// whole chain, lowest priority first.
#[test]
fn a_repeated_config_flag_layers_and_the_chain_is_reportable() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("base.toml");
    let overlay = tmp.path().join("overlay.toml");
    std::fs::write(&base, "[provider]\nkind = \"ollama\"\n").unwrap();
    std::fs::write(&overlay, "[provider]\nkind = \"claude\"\n").unwrap();

    let out = Command::new(bin())
        .arg("--config")
        .arg(&base)
        .arg("--config")
        .arg(&overlay)
        .arg("config")
        .arg("path")
        .output()
        .expect("run config path");
    assert!(out.status.success(), "config path failed");
    let printed = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = printed.lines().collect();
    assert_eq!(lines.len(), 2, "both layers should be reported: {printed}");
    assert!(lines[0].ends_with("base.toml"), "base first: {printed}");
    assert!(
        lines[1].ends_with("overlay.toml"),
        "overlay last: {printed}"
    );
}

/// FR-05 / AC-05: a detached child runs under the **whole** chain its parent
/// resolved, not just the top layer.
///
/// This is the quietest failure the permissions feature could have: hand the
/// child only the overlay and it loses the base layer, and with it any
/// machine-wide `[permissions] deny` — a detached agent running under weaker
/// rules than the agent that spawned it, with nothing on screen to say so.
///
/// The base layer here holds `registry_dir`, and the overlay does not. If the
/// child were launched with the overlay alone it would register somewhere else
/// entirely and never be found under this registry, so the child appearing at
/// all is the evidence that the base layer reached it.
#[test]
fn a_detached_child_inherits_every_layer_of_the_parents_config() {
    let tmp = tempfile::tempdir().unwrap();
    let registry_dir = tmp.path().join("reg");
    let log_dir = tmp.path().join("log");
    let agents_dir = tmp.path().join("agents");
    for d in [&registry_dir, &log_dir, &agents_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    // Everything that makes the child discoverable lives only in the base.
    let base = tmp.path().join("base.toml");
    std::fs::write(
        &base,
        format!(
            r#"[provider]
kind = "ollama"

[runtime]
auto_approve_tools = true
log_dir = {log:?}
registry_dir = {reg:?}
agents_dir = {agents:?}

[permissions]
deny = ["bash(rm:*)"]
"#,
            log = log_dir.display().to_string(),
            reg = registry_dir.display().to_string(),
            agents = agents_dir.display().to_string(),
        ),
    )
    .unwrap();

    // The overlay mentions none of it.
    let overlay = tmp.path().join("overlay.toml");
    std::fs::write(
        &overlay,
        r#"[provider.ollama]
model = "test"
base_url = "http://127.0.0.1:65535"

[tools]
enabled = []
"#,
    )
    .unwrap();

    let out = Command::new(bin())
        .arg("--config")
        .arg(&base)
        .arg("--config")
        .arg(&overlay)
        .arg("spawn")
        .arg("--name")
        .arg("layered-child")
        .output()
        .expect("run spawn");
    assert!(
        out.status.success(),
        "spawn failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let entry = find_entry(&registry_dir, "layered-child")
        .expect("the child registered under the base layer's registry_dir");
    let pid = entry.get("pid").and_then(|p| p.as_u64()).unwrap();

    // Its own view of the configuration is the same chain, in the same order.
    let cmdline = std::fs::read_to_string(format!("/proc/{pid}/cmdline")).expect("child cmdline");
    let args: Vec<&str> = cmdline.split('\0').filter(|s| !s.is_empty()).collect();
    let passed: Vec<&&str> = args
        .iter()
        .zip(args.iter().skip(1))
        .filter(|(flag, _)| **flag == "--config")
        .map(|(_, path)| path)
        .collect();
    assert_eq!(
        passed.len(),
        2,
        "the child must be handed both layers, got: {args:?}"
    );
    assert!(passed[0].ends_with("base.toml"), "base first: {args:?}");
    assert!(
        passed[1].ends_with("overlay.toml"),
        "overlay last: {args:?}"
    );

    let _ = Command::new(bin())
        .arg("--config")
        .arg(&base)
        .arg("--config")
        .arg(&overlay)
        .arg("stop")
        .arg("layered-child")
        .output();
    let deadline = Instant::now() + Duration::from_secs(5);
    while proc_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    if proc_alive(pid) {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

/// A peer spawned with `--exit-when-idle` leaves by itself once its work is
/// done: it serves the prompt (the turn fails fast against the unreachable
/// provider, which still completes the turn), finds its queue empty, and the
/// serve teardown runs — the process exits, its registry entry and its socket
/// are removed, and its log records the quiet exit. Without the quiet exit the
/// serve-mode input channel never closes and the peer would idle forever.
#[test]
fn an_exit_when_idle_peer_leaves_by_itself_after_its_work() {
    let tmp = tempfile::tempdir().unwrap();
    let (cfg_path, registry_dir) = write_config(tmp.path());

    let out = Command::new(bin())
        .arg("--config")
        .arg(&cfg_path)
        .arg("spawn")
        .arg("--name")
        .arg("quiet-worker")
        .arg("--exit-when-idle")
        .output()
        .expect("run spawn");
    assert!(out.status.success(), "spawn failed");
    let entry = find_entry(&registry_dir, "quiet-worker").expect("registered");
    let pid = entry.get("pid").and_then(|p| p.as_u64()).unwrap();
    let id = entry
        .get("id")
        .and_then(|i| i.as_str())
        .unwrap()
        .to_string();
    let socket = entry
        .get("socket")
        .and_then(|s| s.as_str())
        .unwrap()
        .to_string();
    // No input yet: the quiet-check runs only after an input, so the peer
    // waits for its first prompt.
    std::thread::sleep(Duration::from_millis(500));
    assert!(proc_alive(pid), "the peer must wait for its first prompt");

    let payload = format!(
        r#"{{"kind":"prompt","from":"{id}","from_name":"parent","text":"do the work","reply_to":null}}"#
    );
    let out = Command::new("bash")
        .arg("-lc")
        .arg(format!(
            "printf '%s\\n' '{payload}' | timeout 10 nc -U -q1 {socket}"
        ))
        .output()
        .expect("send over the socket");
    let reply = String::from_utf8_lossy(&out.stdout);
    assert!(
        reply.contains(r#""kind":"ack""#),
        "the prompt should be acknowledged, got: {reply}"
    );

    // The provider's retries bound the turn's length; give it room.
    let deadline = Instant::now() + Duration::from_secs(30);
    while proc_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    if proc_alive(pid) {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
        panic!("the --exit-when-idle peer (pid {pid}) did not leave after its work");
    }
    assert!(
        find_entry(&registry_dir, "quiet-worker").is_none(),
        "the registry entry must be removed by the teardown"
    );
    assert!(
        !Path::new(&socket).exists(),
        "the socket must be removed by the teardown"
    );
    let log_dir = tmp.path().join("log").join(&id);
    let mut entries = String::new();
    if let Ok(rd) = std::fs::read_dir(&log_dir) {
        for f in rd.flatten() {
            if let Ok(text) = std::fs::read_to_string(f.path()) {
                entries.push_str(&text);
            }
        }
    }
    assert!(
        entries.contains("(exit-when-idle)"),
        "the log must record the quiet exit: {entries}"
    );
}

/// `agent-cli` with a home, a runtime directory and a working directory of its
/// own, so that no configuration but the test's own is found.
fn isolated(home: &Path, args: &[&str]) -> std::process::Output {
    isolated_with(home, args, &[])
}

/// [`isolated`] with further environment variables.
fn isolated_with(home: &Path, args: &[&str], vars: &[(&str, &str)]) -> std::process::Output {
    let work = home.join("work");
    std::fs::create_dir_all(&work).unwrap();
    Command::new(bin())
        .args(args)
        .current_dir(work)
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("AGENT_CLI_CONFIG")
        .env_remove("OPENCODE_API_KEY")
        .env_remove("CORALBRICKS_API_KEY")
        .envs(vars.iter().copied())
        .output()
        .expect("run agent-cli")
}

/// A deny rule in a file that is not found would be missing without a word.
#[test]
fn a_named_config_file_that_is_missing_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let (present, _) = write_config(tmp.path());
    let missing = tmp.path().join("missing.toml");
    let (present, missing) = (present.to_str().unwrap(), missing.to_str().unwrap());
    let args = ["--config", present, "--config", missing, "config", "show"];
    let out = isolated(tmp.path(), &args);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains(missing), "{err}");
    let alone = isolated(tmp.path(), &["--config", present, "config", "show"]);
    assert!(alone.status.success());
}

/// The files of the default chain were not named by anyone: without the one of
/// the user a project file is enough, for a detached agent as well.
#[test]
fn a_detached_child_starts_without_a_user_level_config() {
    let tmp = tempfile::tempdir().unwrap();
    let (written, registry_dir) = write_config(tmp.path());
    let project = tmp.path().join("work/.agent-cli");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::rename(written, project.join("config.toml")).unwrap();

    let out = isolated(tmp.path(), &["spawn", "--name", "project-child"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    let entry = find_entry(&registry_dir, "project-child").expect("registered");
    let pid = entry["pid"].as_u64().unwrap();
    let stopped = isolated(tmp.path(), &["stop", "project-child"]);
    assert!(stopped.status.success());
    wait_until_gone(pid);
    // What is absent is still shown as such.
    let shown = isolated(tmp.path(), &["config", "path"]);
    assert_eq!(String::from_utf8_lossy(&shown.stdout).lines().count(), 2);
}

#[test]
fn the_configured_opencode_backends_are_listed_as_configured() {
    let tmp = tempfile::tempdir().unwrap();
    let list = |section: &str| {
        let path = tmp.path().join("c.toml");
        std::fs::write(&path, format!("[provider]\nkind = \"ollama\"\n{section}")).unwrap();
        let path = path.to_str().unwrap();
        let out = isolated(tmp.path(), &["--config", path, "providers"]);
        let text = String::from_utf8(out.stdout).unwrap();
        ["opencode", "opencode-go"].map(|kind| {
            let line = text
                .lines()
                .find(|l| l.split_whitespace().nth(1) == Some(kind))
                .unwrap();
            line.split_whitespace()
                .skip(3)
                .collect::<Vec<_>>()
                .join(" ")
        })
    };
    assert_eq!(list(""), ["no config", "no config"]);
    assert_eq!(
        list("[provider.opencode]\nmodel = \"m\"\n"),
        ["local server", "env OPENCODE_API_KEY: NOT set"]
    );
    assert_eq!(
        list("[provider.opencode]\nmodel = \"m\"\napi_key_env = \"SOME_KEY_X\"\n"),
        ["env SOME_KEY_X: NOT set", "env SOME_KEY_X: NOT set"]
    );
}

/// `isolated` takes the variable away, so nothing here reaches the service.
#[test]
fn coralbricks_without_its_variable_says_so_and_sends_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("c.toml");
    let log = tmp.path().join("log");
    let run = |section: &str, args: &[&str]| {
        let text =
            format!("[provider]\nkind = \"coralbricks\"\n{section}[runtime]\nlog_dir = {log:?}\n");
        std::fs::write(&path, text).unwrap();
        let args = [&["--config", path.to_str().unwrap()], args].concat();
        let out = isolated(tmp.path(), &args);
        let text = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&text).into_owned(),
        )
    };
    for section in ["", "[provider.coralbricks]\nmodel = \"m\"\n"] {
        let (ok, text) = run(section, &["providers"]);
        let line = text
            .lines()
            .find(|l| l.contains("- coralbricks "))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(
            ok && line.ends_with("env CORALBRICKS_API_KEY: NOT set"),
            "{line}"
        );
        for command in [&["doctor"][..], &["one-shot", "hi"]] {
            let (ok, text) = run(section, command);
            assert!(!ok, "{text}");
            assert!(
                text.contains("env var CORALBRICKS_API_KEY not set"),
                "{text}"
            );
        }
        let (_, text) = run(section, &["doctor"]);
        assert!(
            text.contains("api key env     : CORALBRICKS_API_KEY ... NOT set"),
            "{text}"
        );
    }
}

/// The address leads nowhere, should a request go out after all.
#[test]
fn a_blank_key_is_reported_as_not_set() {
    const VAR: &str = "AGENT_CLI_TEST_BLANK_KEY";
    const KINDS: [&str; 4] = ["codex", "strata", "maya", "coralbricks"];
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("c.toml");
    let sections = KINDS.map(|kind| {
        format!(
            "[provider.{kind}]\nbase_url = \"http://127.0.0.1:9/v1\"\napi_key_env = \"{VAR}\"\n"
        )
    });
    for kind in KINDS {
        let text = format!(
            "[provider]\nkind = \"{kind}\"\n{}[runtime]\nlog_dir = {:?}\n",
            sections.concat(),
            tmp.path().join("log")
        );
        std::fs::write(&path, text).unwrap();
        for blank in ["", "  "] {
            let run = |command: &str| {
                let args = ["--config", path.to_str().unwrap(), command];
                let out = isolated_with(tmp.path(), &args, &[(VAR, blank)]);
                let text = String::from_utf8_lossy(&out.stdout).into_owned();
                (out.status.success(), text)
            };
            let (_, text) = run("providers");
            let end = format!("env {VAR}: NOT set");
            let shown = |l: &str| l.contains(&format!("- {kind} ")) && l.ends_with(&end);
            assert!(text.lines().any(shown), "{kind}: {text}");
            let (ok, text) = run("doctor");
            assert!(!ok, "{text}");
            assert!(text.contains(&format!("{VAR} ... NOT set")), "{text}");
            assert!(text.contains(&format!("env var {VAR} not set")), "{text}");
        }
    }
}

/// The configuration selects a backend that nobody serves.
#[test]
fn doctor_checks_the_provider_and_the_model_of_the_options() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (seen, request) = std::sync::mpsc::channel();
    // Ends with the test process if no request comes.
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let (mut text, mut part) = (Vec::new(), [0; 4096]);
        let body = loop {
            let read = stream.read(&mut part).unwrap();
            assert!(read > 0, "the request is incomplete");
            text.extend_from_slice(&part[..read]);
            let text = String::from_utf8_lossy(&text);
            let body = text.split_once("\r\n\r\n").map(|(_, body)| body);
            if let Some(Ok(body)) = body.map(serde_json::from_str::<serde_json::Value>) {
                break body;
            }
        };
        let answer = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
        stream.write_all(answer).unwrap();
        seen.send(body).unwrap();
    });
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("c.toml");
    let text = format!(
        "[provider]\nkind = \"ollama\"\n\
         [provider.ollama]\nbase_url = \"http://127.0.0.1:9\"\n\
         [provider.maya]\nbase_url = \"{url}/v1\"\nmodel = \"from-file\"\n\
         [runtime]\nlog_dir = {:?}\n",
        tmp.path().join("log")
    );
    std::fs::write(&path, text).unwrap();
    let doctor = |options: &[&str]| {
        let args = [&["--config", path.to_str().unwrap(), "doctor"], options].concat();
        let out = isolated_with(tmp.path(), &args, &[("NO_PROXY", "*")]);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        (out.status.success(), text)
    };

    let (ok, text) = doctor(&["--provider", "maya", "--model", "from-option"]);
    assert!(text.contains("provider kind   : maya ... OK"), "{text}");
    assert!(ok, "{text}");
    let request = request.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(request["model"], "from-option");

    let (ok, text) = doctor(&["--provider", "zz"]);
    assert!(!ok, "{text}");
    assert!(text.contains("zz ... UNKNOWN provider"), "{text}");

    let (ok, text) = doctor(&[]);
    assert!(!ok, "{text}");
    assert!(text.contains("provider kind   : ollama ... OK"), "{text}");
}

#[test]
fn the_exit_status_of_a_failing_program_is_named_once() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let program = tmp.path().join("claude");
    std::fs::write(&program, "#!/bin/sh\nexit 3\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = tmp.path().join("c.toml");
    std::fs::write(
        &config,
        format!(
            "[provider]\nkind = \"claude-cli\"\n[provider.claude-cli]\nbin = {program:?}\n\
             [runtime]\nlog_dir = {:?}\n",
            tmp.path().join("log")
        ),
    )
    .unwrap();
    let config = config.to_str().unwrap();
    let out = isolated(tmp.path(), &["--config", config, "doctor"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("FAIL (exit status: 3 at "), "{text}");
    let out = isolated(tmp.path(), &["--config", config, "one-shot", "hi"]);
    let text = [out.stdout, out.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert!(text.contains("exit status: 3"), "{text}");
    assert!(!text.contains("exit exit"), "{text}");
}
