//! End-to-end tests of `agent-cli setup`, each with a home directory of its own.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        let home = Self(tempfile::tempdir().unwrap());
        std::fs::create_dir(home.path().join("work")).unwrap();
        home
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn config(&self) -> PathBuf {
        self.path().join(".config/agent-cli/config.toml")
    }

    /// As aiprj leaves it: without a provider.
    fn add_project_file(&self) {
        let file = self.path().join("work/.agent-cli/config.toml");
        write(&file, "[runtime]\nauto_approve_tools = true\n");
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-cli"));
        command
            .args(args)
            .current_dir(self.path().join("work"))
            .env("HOME", self.path())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("AGENT_CLI_CONFIG")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
}

fn write(file: &Path, text: &str) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

fn stdout(out: &Output) -> String {
    assert!(out.status.success(), "{}", stderr(out));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_missing_file_is_created_and_named() {
    let home = Home::new();
    let said = stdout(&home.run(&["setup"]));
    assert!(said.contains(home.config().to_str().unwrap()), "{said}");
    assert!(said.contains("provider: claude-cli\n"), "{said}");
    assert!(said.contains("run `agent-cli config edit`"), "{said}");

    // It is the file of a first start.
    let other = Home::new();
    stdout(&other.run(&["config", "show"]));
    let text = |home: &Home| std::fs::read_to_string(home.config()).unwrap();
    assert_eq!(text(&home), text(&other));
}

#[test]
fn beside_a_project_file_it_makes_the_configuration_complete() {
    let home = Home::new();
    home.add_project_file();
    let out = home.run(&["config", "show"]);
    assert!(stderr(&out).contains("missing field `provider`"));
    assert!(!home.config().exists());

    let said = stdout(&home.run(&["setup"]));
    assert!(said.contains("edit that file"), "{said}");
    let shown = stdout(&home.run(&["config", "show"]));
    assert!(shown.contains("kind = \"claude-cli\""), "{shown}");
    assert!(shown.contains("auto_approve_tools = true"), "{shown}");
}

#[test]
fn an_existing_file_is_left_alone_whatever_it_holds() {
    for text in ["[provider]\nkind = \"ollama\"\n", "not = [toml", ""] {
        let home = Home::new();
        write(&home.config(), text);
        let said = stdout(&home.run(&["setup"]));
        assert!(said.contains("exists already"), "{said}");
        assert!(said.contains(home.config().to_str().unwrap()), "{said}");
        assert_eq!(std::fs::read_to_string(home.config()).unwrap(), text);
    }
}

#[test]
fn the_path_follows_xdg_and_not_the_named_configuration() {
    let home = Home::new();
    let absent = home.path().join("absent.toml");
    let xdg = home.path().join("xdg");
    let out = home
        .command(&["setup"])
        .env("AGENT_CLI_CONFIG", &absent)
        .env("XDG_CONFIG_HOME", &xdg)
        .output()
        .unwrap();
    assert!(stdout(&out).contains("edit that file"));
    assert!(xdg.join("agent-cli/config.toml").is_file());
    assert!(!absent.exists() && !home.config().exists());

    stdout(&home.run(&["--config", absent.to_str().unwrap(), "setup"]));
    assert!(!absent.exists() && home.config().is_file());
}

#[test]
fn a_link_that_leads_nowhere_is_an_error_that_names_it() {
    let home = Home::new();
    let target = home.path().join("dotfiles.toml");
    std::fs::create_dir_all(home.config().parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&target, home.config()).unwrap();
    let out = home.run(&["setup"]);
    assert_eq!(out.status.code(), Some(1));
    let error = stderr(&out);
    assert!(error.contains(home.config().to_str().unwrap()), "{error}");
    assert!(error.contains(target.to_str().unwrap()), "{error}");
    assert!(!target.exists());
}

#[test]
fn a_file_that_cannot_be_created_is_an_error_with_its_reason() {
    let home = Home::new();
    // A file in the place of the directory stops root as well.
    write(&home.path().join(".config"), "");
    let out = home.run(&["setup"]);
    assert_eq!(out.status.code(), Some(1));
    let error = stderr(&out);
    assert!(error.contains(home.config().to_str().unwrap()), "{error}");
    assert!(error.contains("os error"), "{error}");
}
