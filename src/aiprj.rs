//! `agent-cli --setup-aiprj[=DIR]`: set up aiprj in a directory.
//!
//! The installer of aiprj is downloaded and run, so what is set up is decided
//! there and not here. This adds what the installer does not do: it asks before
//! files of the user are replaced, and says which safeguards the installed
//! configuration switches off. No configuration of agent-cli is read for it.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::signal::unix::{signal, SignalKind};

use crate::app::Termination;
use crate::config;
use crate::error::{AppError, Result};
use crate::shell::{own_group, terminate};

/// Also the installer's own default.
const DEFAULT_BRANCH: &str = "main";
const CONFIG: &str = ".agent-cli/config.toml";
/// What the installer replaces without a question although it may be the user's.
const REPLACED: [&str; 2] = [CONFIG, ".claude/settings.json"];

pub async fn run(dir: &Path) -> Result<()> {
    let dir = target(dir);
    let present = replaced_files(&dir);
    if !present.is_empty() && !confirm(&present)? {
        println!("aborted, nothing was changed.");
        return Ok(());
    }
    let branch = std::env::var_os("AIPRJ_BRANCH").map(|b| b.to_string_lossy().into_owned());
    let script = download(&script_url(branch.as_deref())).await?;
    // Listening begins before there is anything that a signal would leave behind.
    // SIGQUIT, `Ctrl-\` at a terminal, does not reach the installer by itself either.
    let mut termination = Termination::listen();
    let mut quit = signal(SignalKind::quit())?;
    let interrupted = async {
        tokio::select! {
            _ = termination.received() => {}
            _ = quit.recv() => {}
        }
    };
    install(&script, &dir, interrupted).await?;
    if let Some(notice) = notice(&dir.join(CONFIG)) {
        println!("{notice}");
    }
    if let Some(notice) = config::default_path().ok().and_then(|p| missing(&p)) {
        println!("{notice}");
    }
    Ok(())
}

/// DIR as the installer can take it. The shell leaves the `~` of
/// `--setup-aiprj=~/x` alone, and the installer hands a leading `-` on to
/// commands that would read it as an option.
fn target(dir: &Path) -> PathBuf {
    match dir.to_str() {
        Some(text) if text.starts_with('-') => Path::new(".").join(text),
        Some(text) => PathBuf::from(shellexpand::tilde(text).as_ref()),
        None => dir.to_path_buf(),
    }
}

/// The files in `dir` that the installer would replace. Links count, whatever
/// they lead to: the installer writes through them.
fn replaced_files(dir: &Path) -> Vec<String> {
    REPLACED
        .iter()
        .map(|name| dir.join(name))
        .filter(|path| path.symlink_metadata().is_ok())
        .map(|path| match std::fs::read_link(&path) {
            Ok(to) => format!("{} (a link to {})", path.display(), to.display()),
            Err(_) => path.display().to_string(),
        })
        .collect()
}

fn confirm(present: &[String]) -> Result<bool> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return Err(AppError::Other(format!(
            "refusing to set up aiprj without a TTY, because it would replace {}; \
             nothing was changed",
            present.join(" and ")
        )));
    }
    println!("setting up aiprj replaces:");
    for file in present {
        println!("  {file}");
    }
    print!("continue? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| AppError::Other(format!("failed to read confirmation: {e}")))?;
    let ans = line.trim().to_ascii_lowercase();
    Ok(ans == "y" || ans == "yes")
}

/// The installer reads `AIPRJ_BRANCH` in the same way for the files it fetches.
fn script_url(branch: Option<&str>) -> String {
    let branch = branch.filter(|b| !b.is_empty()).unwrap_or(DEFAULT_BRANCH);
    format!("https://raw.githubusercontent.com/aquaxis/aiprj/{branch}/install.sh")
}

async fn download(url: &str) -> Result<String> {
    let failed = |reason: String| {
        AppError::Other(format!(
            "cannot download the aiprj installer from {url}: {reason}"
        ))
    };
    let client = reqwest::Client::builder()
        .user_agent(concat!("agent-cli/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()?;
    let fetch = async {
        let response = client.get(url).send().await?.error_for_status()?;
        response.text().await
    };
    fetch
        .await
        .map_err(|e| failed(with_causes(&e.without_url())))
}

/// reqwest keeps the reason, such as a failed name lookup, in the causes.
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(e) = cause {
        text.push_str(&format!(": {e}"));
        cause = e.source();
    }
    text
}

/// Run the installer for `dir`. It gets a new directory to itself: with a
/// checkout of aiprj around it, it would install that one. Its own temporary
/// files go there too, as it leaves them behind when it is killed.
///
/// It is ended when `interrupted` is, with everything it started.
async fn install(script: &str, dir: &Path, interrupted: impl Future<Output = ()>) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("install.sh");
    std::fs::write(&path, script)?;
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg(&path)
        .arg("--")
        .arg(dir)
        .env("TMPDIR", tmp.path())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    own_group(&mut cmd);
    // Safety: signal(2) only. A terminal set to `tostop` would stop a group in the
    // background that writes to it.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGTTOU, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| AppError::Other(format!("failed to run sh: {e}")))?;
    // Dropped before the directory is.
    let _group = child.id().map(|pid| Group(pid as libc::pid_t));
    let failure = tokio::select! {
        status = child.wait() => match status? {
            status if status.success() => return Ok(()),
            status => format!("the aiprj installer failed ({status})"),
        },
        _ = interrupted => {
            terminate(&mut child).await;
            "interrupted by a signal".to_string()
        }
    };
    Err(AppError::Other(format!(
        "{failure}; aiprj may be set up in part in {}",
        dir.display()
    )))
}

/// The process group of the installer. Dropping it ends what is left of it and waits
/// until that is gone, within a limit.
struct Group(libc::pid_t);

impl Drop for Group {
    fn drop(&mut self) {
        let begun = Instant::now();
        // Safety: plain kill(2). It fails when no process is left in the group.
        while unsafe { libc::kill(-self.0, libc::SIGKILL) } == 0
            && begun.elapsed() < Duration::from_secs(1)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// What the installed configuration switches on, if it does.
fn notice(config: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config).ok()?;
    let toml: toml::Value = text.parse().ok()?;
    let approves = toml
        .get("runtime")
        .and_then(|runtime| runtime.get("auto_approve_tools"))
        .and_then(toml::Value::as_bool)
        == Some(true);
    let spawns = toml
        .get("tools")
        .and_then(|tools| tools.get("enabled"))
        .and_then(toml::Value::as_array)
        .is_some_and(|tools| tools.iter().any(|tool| tool.as_str() == Some("spawn")));
    let mut on = Vec::new();
    if approves {
        on.push("tools run without a question ([runtime] auto_approve_tools)");
    }
    if spawns {
        on.push("agents may create agents (\"spawn\" in [tools] enabled)");
    }
    (!on.is_empty()).then(|| {
        format!(
            "notice: when agent-cli is started in that directory, {}. To change it, edit {}",
            on.join(" and "),
            config.display()
        )
    })
}

/// What to do about a missing user-level configuration: the installed one names
/// no provider, and beside it agent-cli does not generate the other.
fn missing(user_config: &Path) -> Option<String> {
    if user_config.exists() {
        return None;
    }
    let shown = user_config.display();
    // `setup` leaves alone what is there.
    Some(match std::fs::read_link(user_config) {
        Ok(to) => format!(
            "notice: your own configuration, {shown}, is a link to {}, which cannot be read. \
             Create that file, or remove the link and run `agent-cli setup`",
            to.display()
        ),
        Err(_) => format!(
            "notice: your own configuration, {shown}, does not exist yet. \
             `agent-cli setup` creates it"
        ),
    })
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn the_script_is_of_the_branch_the_installer_uses() {
        let main = "https://raw.githubusercontent.com/aquaxis/aiprj/main/install.sh";
        assert_eq!(script_url(None), main);
        assert_eq!(script_url(Some("")), main);
        assert_eq!(
            script_url(Some("feat/x")),
            "https://raw.githubusercontent.com/aquaxis/aiprj/feat/x/install.sh"
        );
    }

    #[test]
    fn the_target_is_never_an_option_and_has_no_tilde() {
        assert_eq!(target(Path::new(".")), Path::new("."));
        assert_eq!(target(Path::new("a b")), Path::new("a b"));
        assert_eq!(target(Path::new("-x")), Path::new("./-x"));
        let home = PathBuf::from(shellexpand::tilde("~").as_ref());
        assert_eq!(target(Path::new("~/x")), home.join("x"));
    }

    #[test]
    fn only_files_that_are_there_are_named() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(replaced_files(&dir.join("absent")).is_empty());
        write(&dir.join(".aiprj/instructions.md"), "mine");
        write(&dir.join(".claude/settings.local.json"), "{}");
        assert!(replaced_files(dir).is_empty());

        let settings = dir.join(".claude/settings.json");
        write(&settings, "{}");
        assert_eq!(replaced_files(dir), [settings.display().to_string()]);
        let config = dir.join(CONFIG);
        write(&config, "");
        assert_eq!(
            replaced_files(dir),
            [config.display().to_string(), settings.display().to_string()]
        );
    }

    #[test]
    fn a_link_is_named_with_the_file_it_leads_to() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join(CONFIG);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        // It leads nowhere, and still counts.
        std::os::unix::fs::symlink("/absent/shared.toml", &config).unwrap();
        assert_eq!(
            replaced_files(tmp.path()),
            [format!(
                "{} (a link to /absent/shared.toml)",
                config.display()
            )]
        );
    }

    /// The stand-in writes down its arguments and what is beside it.
    #[tokio::test]
    async fn the_installer_gets_the_directory_as_one_argument() {
        let tmp = tempfile::tempdir().unwrap();
        let seen = tmp.path().join("seen");
        let script = format!(
            "{{ printf '%s\\n' \"$@\"; ls -A \"${{0%/*}}\"; echo \"$0\"; cat; }} > '{}'",
            seen.display()
        );
        for dir in ["/a dir/with  spaces", "./-x", "$(id);'\"*"] {
            install(&script, Path::new(dir), pending()).await.unwrap();
            let seen = std::fs::read_to_string(&seen).unwrap();
            let lines: Vec<&str> = seen.lines().collect();
            assert_eq!(lines[..3], ["--", dir, "install.sh"]);
            assert_eq!(lines.len(), 4, "stdin must be empty: {seen}");
            let script_dir = Path::new(lines[3]).parent().unwrap();
            assert!(!script_dir.exists(), "{script_dir:?} was left behind");
        }
    }

    #[tokio::test]
    async fn a_failed_installer_is_an_error_with_its_status() {
        let dir = Path::new("some/dir");
        let error = install("exit 3", dir, pending())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("exit status: 3"), "{error}");
        assert!(error.contains("some/dir"), "{error}");
        let error = install("kill -9 $$", dir, pending())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("signal: 9"), "{error}");
    }

    #[test]
    fn a_missing_user_configuration_leads_to_setup() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config.toml");
        let notice = missing(&config).unwrap();
        assert!(notice.contains("`agent-cli setup`"), "{notice}");
        assert!(notice.contains(&config.display().to_string()), "{notice}");
        write(&config, "");
        assert_eq!(missing(&config), None);
    }

    /// `setup` refuses this one.
    #[test]
    fn a_user_configuration_that_is_a_dangling_link_has_to_be_repaired_first() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config.toml");
        std::os::unix::fs::symlink("/absent/dotfiles.toml", &config).unwrap();
        let notice = missing(&config).unwrap();
        assert!(notice.contains("/absent/dotfiles.toml"), "{notice}");
        assert!(notice.contains("remove the link"), "{notice}");
        assert!(!notice.contains("creates it"), "{notice}");
    }

    /// The installer has begun once `begun` is there.
    async fn begun(begun: &Path) {
        while !begun.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A signal to agent-cli alone reaches none of the programs the installer runs.
    #[tokio::test]
    async fn nothing_of_an_interrupted_installer_goes_on() {
        // As `sh` waits for curl, and with a program that does not heed SIGTERM and
        // writes into the temporary directory to the last.
        for work in [
            "sh -c 'sleep 1; touch \"$0/late\"' \"$2\"",
            "sh -c 'trap \"\" TERM; i=0; while [ $i -lt 100000 ]; do i=$((i+1)); \
             : > \"$TMPDIR/$i\"; done; touch \"$0/late\"' \"$2\"",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let started = tmp.path().join("started");
            let script = format!("echo \"$TMPDIR\" > \"$2/dir\"; touch \"$2/started\"\n{work}\n:");
            let error = install(&script, tmp.path(), begun(&started)).await;
            let error = error.unwrap_err().to_string();
            assert!(error.contains("interrupted"), "{error}");
            let own = std::fs::read_to_string(tmp.path().join("dir")).unwrap();
            assert!(!Path::new(own.trim()).exists(), "{own} was left behind");
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert!(!tmp.path().join("late").exists(), "{work} went on");
            assert!(!Path::new(own.trim()).exists(), "{own} came back");
        }
    }

    #[tokio::test]
    async fn nothing_outlives_the_installer_however_it_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let started = tmp.path().join("started");
        let late =
            |end: &str| format!("(sleep 1; touch \"$2/late\") & touch \"$2/started\"\n{end}");
        install(&late("exit 0"), tmp.path(), pending())
            .await
            .unwrap();
        install(&late("exit 3"), tmp.path(), pending())
            .await
            .unwrap_err();
        std::fs::remove_file(&started).unwrap();
        // Given up without a word, as by a panic.
        let script = late("wait");
        tokio::select! {
            _ = install(&script, tmp.path(), pending()) => panic!("it cannot be over"),
            _ = begun(&started) => {}
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!tmp.path().join("late").exists());
    }

    #[tokio::test]
    async fn the_notice_names_only_what_the_installed_file_switches_on() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("new project");
        let config = dir.join(CONFIG);
        assert_eq!(notice(&config), None);

        let script = r#"mkdir -p "$2/.agent-cli"
printf '[runtime]\nauto_approve_tools = true\n[tools]\nenabled = ["bash", "spawn"]\n' > "$2/.agent-cli/config.toml""#;
        install(script, &dir, pending()).await.unwrap();
        let both = notice(&config).unwrap();
        assert!(both.contains("auto_approve_tools"), "{both}");
        assert!(both.contains("spawn"), "{both}");
        assert!(both.contains(&config.display().to_string()), "{both}");

        write(&config, "[runtime]\nauto_approve_tools = true\n");
        assert!(!notice(&config).unwrap().contains("spawn"));
        write(&config, "[tools]\nenabled = [\"spawn\"]\n");
        assert!(!notice(&config).unwrap().contains("auto_approve_tools"));
        for off in [
            "",
            "# auto_approve_tools = true, \"spawn\"\n",
            "[runtime]\nauto_approve_tools = false\n[tools]\nenabled = [\"bash\"]\n",
            "not toml",
        ] {
            write(&config, off);
            assert_eq!(notice(&config), None, "{off:?}");
        }
    }
}
