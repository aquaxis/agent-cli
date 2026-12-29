//! A child agent, `agent-cli run` with a pipe as its input, and the messages it
//! takes over its socket.

use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use toml::Table;

use crate::program::{Program, Running, Sandbox};

const POLL: Duration = Duration::from_millis(100);
/// How long a child may take to answer a message.
const REPLY: Duration = Duration::from_secs(10);

pub struct Peer {
    // Ahead of the sandbox, whose directory it uses until it has ended.
    process: Running,
    sandbox: Sandbox,
    pub id: String,
    pub socket: PathBuf,
    pub meta_path: PathBuf,
}

impl Peer {
    /// Start a child with `config` and wait until it is in the registry.
    pub fn start(program: &Program, config: Table, name: &str, limit: Duration) -> Result<Self> {
        let sandbox = Sandbox::new(config)?;
        let args = ["run", "--name", name, "--auto-approve-tools"];
        let mut process = program.start(&sandbox, &args, Stdio::piped())?;
        let deadline = Instant::now() + limit;
        loop {
            let entry = sandbox.registry().into_iter().find_map(|(path, entry)| {
                let id = entry["id"].as_str()?.to_string();
                let socket = PathBuf::from(entry["socket"].as_str()?);
                (entry["name"] == name && socket.exists()).then_some((path, id, socket))
            });
            if let Some((meta_path, id, socket)) = entry {
                return Ok(Self {
                    process,
                    sandbox,
                    id,
                    socket,
                    meta_path,
                });
            }
            let failure = match process.wait(Duration::ZERO)? {
                Some(status) => format!("child agent ended before it registered ({status})"),
                None if Instant::now() >= deadline => {
                    let limit = limit.as_secs();
                    format!("child agent did not register within {limit}s")
                }
                None => {
                    std::thread::sleep(POLL);
                    continue;
                }
            };
            drop(process);
            bail!("{failure}\n{}", sandbox.messages());
        }
    }

    pub fn ping(&self) -> Result<()> {
        self.expect(json!({ "kind": "ping" }), "pong")
    }

    pub fn prompt(&self, text: &str) -> Result<()> {
        let prompt = json!({
            "kind": "prompt",
            "from": format!("agent-{}", ulid::Ulid::new()),
            "from_name": "selftest-driver",
            "text": text,
            "reply_to": null,
        });
        self.expect(prompt, "ack")
    }

    /// Send `message`, which the child has to answer with the kind `expected`.
    fn expect(&self, message: Value, expected: &str) -> Result<()> {
        let kind = &message["kind"];
        let reply = self
            .send(&message)
            .map_err(|e| self.failed(&format!("ipc send ({kind}): {e:#}")))?;
        ensure!(
            reply["kind"] == expected,
            "unexpected IPC response ({kind}): {reply}"
        );
        Ok(())
    }

    /// One line there and one line back, on a connection of its own.
    fn send(&self, message: &Value) -> Result<Value> {
        let mut stream = UnixStream::connect(&self.socket).context("connect")?;
        stream.set_read_timeout(Some(REPLY))?;
        stream.set_write_timeout(Some(REPLY))?;
        stream.write_all(format!("{message}\n").as_bytes())?;
        stream.shutdown(Shutdown::Write)?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line)?;
        ensure!(!line.is_empty(), "no response from peer");
        Ok(serde_json::from_str(&line)?)
    }

    /// The first answer of the model in the child's log.
    pub fn answer(&self, limit: Duration) -> Result<String> {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            for event in self.log() {
                let text = |key: &str| event[key].as_str().unwrap_or_default().to_string();
                match event["kind"].as_str() {
                    Some("assistant") if !text("text").trim().is_empty() => {
                        return Ok(text("text"));
                    }
                    Some("error") => bail!("the peer's turn failed: {}", text("message")),
                    _ => {}
                }
            }
            std::thread::sleep(POLL);
        }
        let limit = limit.as_secs();
        Err(self.failed(&format!("no assistant response observed within {limit}s")))
    }

    fn log(&self) -> Vec<Value> {
        let dir = self.sandbox.path("log").join(&self.id);
        let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
        files
            .filter_map(|file| std::fs::read_to_string(file.path()).ok())
            .flat_map(|text| {
                let events = text.lines().map(serde_json::from_str);
                events.flatten().collect::<Vec<Value>>()
            })
            .collect()
    }

    pub fn end_of_input(&mut self) {
        self.process.0.stdin = None;
    }

    pub fn ends_within(&mut self, limit: Duration) -> Result<bool> {
        Ok(self.process.wait(limit)?.is_some())
    }

    /// `message` with what the child said on stderr.
    fn failed(&self, message: &str) -> anyhow::Error {
        anyhow!("{message}\n{}", self.sandbox.messages())
    }
}
