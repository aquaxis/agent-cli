//! The program under test, its configuration, and a `one-shot` of it.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tempfile::TempDir;
use toml::{Table, Value};

/// How long the answer of the provider may take after its first character.
const ANSWER: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(2);

/// What the model is told of its part. A persona of its own also keeps those of
/// the user and of the directory out.
const PERSONA: &str = "---
role: a tester
---
You are a tester. Do exactly what the prompt says.
";

pub struct Program {
    pub bin: PathBuf,
}

impl Program {
    fn command(&self, configs: &[impl AsRef<Path>]) -> Command {
        let mut command = Command::new(&self.bin);
        // This may itself run below an agent, which is not the one to report to.
        command.env_remove("AGENT_CLI_ANCESTORS");
        // Its messages are repeated here, also into a file.
        command.env("NO_COLOR", "1");
        for config in configs {
            command.arg("--config").arg(config.as_ref());
        }
        command
    }

    /// The configuration in effect with the files `configs`, or with the default
    /// ones if there are none. What the program says about it goes to stderr.
    pub fn effective_config(&self, configs: &[PathBuf]) -> Result<Table> {
        let output = self
            .command(configs)
            .args(["config", "show"])
            .stderr(Stdio::inherit())
            .output()
            .with_context(|| format!("cannot start {}", self.bin.display()))?;
        if !output.status.success() {
            bail!("the configuration cannot be used ({})", output.status);
        }
        toml::from_str(&String::from_utf8(output.stdout)?)
            .context("cannot read the output of `config show`")
    }

    /// `agent-cli <args>` in `sandbox`, its messages kept there.
    pub fn start(&self, sandbox: &Sandbox, args: &[&str], input: Stdio) -> Result<Running> {
        let mut command = self.sandboxed(sandbox)?;
        command.args(args).stdin(input).stdout(Stdio::null());
        Running::start(&mut command)
    }

    /// `agent-cli one-shot <prompt>` in `sandbox`, its output kept there.
    pub fn one_shot(&self, sandbox: &Sandbox, prompt: &str) -> Result<Command> {
        let persona = sandbox.path("persona.md");
        std::fs::write(&persona, PERSONA)?;
        let mut command = self.sandboxed(sandbox)?;
        command
            .arg("--persona")
            .arg(persona)
            .args(["one-shot", "--quiet", prompt])
            .stdin(Stdio::null())
            .stdout(File::create(sandbox.path("stdout"))?);
        Ok(command)
    }

    fn sandboxed(&self, sandbox: &Sandbox) -> Result<Command> {
        let mut command = self.command(&[sandbox.path("config.toml")]);
        command.stderr(File::create(sandbox.path("stderr"))?);
        Ok(command)
    }
}

/// Do not send requests for a server of this machine to the user's proxy.
pub fn without_proxy(command: &mut Command) {
    command.env("NO_PROXY", "*").env("no_proxy", "*");
}

/// The table `name` of `config`, made if it is not there.
pub fn section<'a>(config: &'a mut Table, name: &str) -> &'a mut Table {
    let value = config
        .entry(name)
        .or_insert_with(|| Value::Table(Table::new()));
    if !value.is_table() {
        *value = Value::Table(Table::new());
    }
    value.as_table_mut().expect("a table")
}

/// A temporary directory with a configuration, whose runtime files lie in it as
/// well.
pub struct Sandbox {
    dir: TempDir,
    /// The provider of the configuration and its model, `-` where none is written.
    agent: (String, String),
}

impl Sandbox {
    pub fn new(mut config: Table) -> Result<Self> {
        let dir = TempDir::new().context("cannot create a temporary directory")?;
        let runtime = section(&mut config, "runtime");
        for (key, name) in [
            ("registry_dir", "reg"),
            ("log_dir", "log"),
            ("agents_dir", "agents"),
        ] {
            let path = dir.path().join(name);
            std::fs::create_dir(&path)?;
            runtime.insert(key.into(), path.display().to_string().into());
        }
        runtime.insert("persona_file".into(), "".into());
        runtime.insert("auto_approve_tools".into(), true.into());
        std::fs::write(dir.path().join("config.toml"), toml::to_string(&config)?)?;
        let provider = section(&mut config, "provider");
        let kind = provider.get("kind").and_then(Value::as_str).unwrap_or("-");
        let entry = provider.get(kind).and_then(|entry| entry.get("model"));
        let model = entry.and_then(Value::as_str).unwrap_or("-");
        let agent = (kind.to_string(), model.to_string());
        Ok(Self { dir, agent })
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// What the program wrote to stderr. The file it names there as its
    /// configuration is gone when somebody reads the message.
    pub fn messages(&self) -> String {
        let text = std::fs::read(self.path("stderr")).unwrap_or_default();
        let config = self.path("config.toml").display().to_string();
        String::from_utf8_lossy(&text)
            .replace(&config, "(the output of `agent-cli config show`)")
            .trim()
            .to_string()
    }

    /// The registry entries that can be read, each with its file.
    pub fn registry(&self) -> Vec<(PathBuf, serde_json::Value)> {
        let files = std::fs::read_dir(self.path("reg")).into_iter().flatten();
        files
            .flatten()
            .map(|file| file.path())
            .filter(|path| path.extension().is_some_and(|e| e == "json"))
            .filter_map(|path| {
                let entry = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
                Some((path, entry))
            })
            .collect()
    }
}

/// A started process, which does not outlive this value.
pub struct Running(pub Child);

impl Running {
    fn start(command: &mut Command) -> Result<Self> {
        let child = command.spawn();
        let program = command.get_program().to_string_lossy();
        Ok(Self(
            child.with_context(|| format!("cannot start {program}"))?,
        ))
    }

    /// The exit status, or `None` if the process still runs after `limit`.
    pub fn wait(&mut self, limit: Duration) -> std::io::Result<Option<ExitStatus>> {
        let deadline = Instant::now() + limit;
        loop {
            let status = self.0.try_wait()?;
            if status.is_some() || Instant::now() >= deadline {
                return Ok(status);
            }
            std::thread::sleep(POLL);
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Asked first, so that it can end what it has started itself.
        if let Ok(None) = self.0.try_wait() {
            // SAFETY: the child has not been waited for, so the pid is its own.
            unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
        }
        if !matches!(self.wait(Duration::from_secs(5)), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// How long a `one-shot` may take.
pub enum Limit {
    Whole(Duration),
    /// [`ANSWER`] from the first character on. Until then the limits of the
    /// configuration apply: a local model may have to be loaded.
    OfTheAnswer,
}

pub struct Answer {
    pub text: String,
    /// Provider and model as the program entered them into its registry; those of
    /// the configuration if it was gone too soon to be seen there.
    pub agent: (String, String),
}

/// Run a command of [`Program::one_shot`] to its end. A failure carries what the
/// program said about it.
pub fn run_one_shot(command: &mut Command, sandbox: &Sandbox, limit: Limit) -> Result<Answer> {
    let mut process = Running::start(command)?;
    let stdout = sandbox.path("stdout");
    let mut deadline = match limit {
        Limit::Whole(limit) => Some(Instant::now() + limit),
        Limit::OfTheAnswer => None,
    };
    let mut agent = None;
    let status = loop {
        if let Some(status) = process.wait(POLL)? {
            break status;
        }
        if agent.is_none() {
            agent = sandbox.registry().first().and_then(|(_, entry)| {
                let text = |key: &str| Some(entry[key].as_str()?.to_string());
                Some((text("provider")?, text("model")?))
            });
        }
        if deadline.is_none() && std::fs::metadata(&stdout)?.len() > 0 {
            deadline = Some(Instant::now() + ANSWER);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            drop(process);
            bail!("selftest timed out\n{}", sandbox.messages());
        }
    };
    if !status.success() {
        let messages = sandbox.messages();
        match messages.strip_prefix("error: ").unwrap_or(&messages) {
            "" => bail!("agent-cli one-shot failed ({status}) without a message"),
            message => bail!("{message}"),
        }
    }
    let text = std::fs::read(stdout)?;
    Ok(Answer {
        text: String::from_utf8_lossy(&text).into_owned(),
        agent: agent.unwrap_or_else(|| sandbox.agent.clone()),
    })
}
