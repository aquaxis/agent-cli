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
#[path = "../tests/unit/aiprj.rs"]
mod tests;
