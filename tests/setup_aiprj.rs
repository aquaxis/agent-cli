//! End-to-end tests of `--setup-aiprj` up to the download, which a proxy that
//! nobody listens on keeps from the network.

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn agent_cli(tmp: &Path, args: &[&str]) -> Output {
    let scratch = tmp.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    Command::new(env!("CARGO_BIN_EXE_agent-cli"))
        .args(args)
        .current_dir(tmp)
        .env("HOME", tmp)
        .env("XDG_CONFIG_HOME", tmp.join("xdg"))
        .env("TMPDIR", &scratch)
        // The option has to work without a usable configuration.
        .env("AGENT_CLI_CONFIG", tmp.join("absent.toml"))
        .env_remove("AIPRJ_BRANCH")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env("https_proxy", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn without_a_terminal_existing_files_are_named_and_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("my project");
    for (name, text) in [
        (".agent-cli/config.toml", "not = [toml"),
        (".claude/settings.json", "{}"),
    ] {
        let file = dir.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    let out = agent_cli(tmp.path(), &["--setup-aiprj=my project"]);
    assert_eq!(out.status.code(), Some(1));
    let error = stderr(&out);
    assert!(
        error.contains("my project/.agent-cli/config.toml"),
        "{error}"
    );
    assert!(
        error.contains("my project/.claude/settings.json"),
        "{error}"
    );
    assert!(!error.contains("download"), "{error}");
    let config = std::fs::read_to_string(dir.join(".agent-cli/config.toml")).unwrap();
    assert_eq!(config, "not = [toml");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
}

#[test]
fn a_failed_download_is_an_error_and_leaves_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let out = agent_cli(tmp.path(), &["--setup-aiprj=new"]);
    assert_eq!(out.status.code(), Some(1));
    let error = stderr(&out);
    assert!(error.contains("aiprj/main/install.sh"), "{error}");
    assert!(error.contains("refused"), "the reason is missing: {error}");
    assert!(!tmp.path().join("new").exists());
    let scratch = std::fs::read_dir(tmp.path().join("scratch")).unwrap();
    assert_eq!(scratch.count(), 0);
}

#[test]
fn a_subcommand_beside_it_is_a_usage_error() {
    let tmp = tempfile::tempdir().unwrap();
    for args in [
        &["--setup-aiprj", "list"][..],
        &["--setup-aiprj=new", "run"],
        &["--setup-aiprj="],
    ] {
        let out = agent_cli(tmp.path(), args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
        assert!(stderr(&out).contains("--setup-aiprj"), "{args:?}");
    }
    assert!(!tmp.path().join("new").exists());
}
