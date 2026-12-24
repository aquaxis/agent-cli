//! End-to-end tests of `serve --sub-agent`, with the test in the place of the
//! main agent: it holds the other end of the socket pair the process has as its
//! stdin. The provider is a local server that speaks the ollama protocol and
//! plays back what each test wants the model to say.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Far more than anything here takes; only a hang reaches it.
const LIMIT: Duration = Duration::from_secs(20);

/// What the model does with one request.
enum Turn {
    Says(&'static str),
    Calls(&'static str, Value),
    /// Starts an answer and never finishes it.
    Stalls(&'static str),
    Refuses,
}

struct Model {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Model {
    fn start(turns: Vec<Turn>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        // Ends with the test process.
        std::thread::spawn(move || {
            let mut turns = VecDeque::from(turns);
            let mut stalled = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                seen.lock().unwrap().push(read_request(&mut stream));
                let turn = turns.pop_front().unwrap_or(Turn::Says("nothing planned"));
                let status = match turn {
                    Turn::Refuses => "401 Unauthorized",
                    _ => "200 OK",
                };
                let head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n\r\n");
                stream.write_all(head.as_bytes()).unwrap();
                let (message, done) = match turn {
                    Turn::Says(text) => (json!({ "content": text }), true),
                    Turn::Calls(name, arguments) => {
                        let function = json!({ "name": name, "arguments": arguments });
                        let call = json!({ "id": "c1", "function": function });
                        (json!({ "content": "", "tool_calls": [call] }), true)
                    }
                    Turn::Stalls(text) => (json!({ "content": text }), false),
                    Turn::Refuses => continue,
                };
                let line = json!({ "message": message, "done": done });
                stream.write_all(format!("{line}\n").as_bytes()).unwrap();
                if !done {
                    stalled.push(stream);
                }
            }
        });
        Self { url, requests }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> Value {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
        if line.trim().is_empty() {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// A directory with everything the sub-agent reads and writes.
struct Home {
    dir: tempfile::TempDir,
    config: PathBuf,
}

impl Home {
    fn new(url: &str, extra: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        let config = dir.path().join("config.toml");
        let text = format!(
            r#"[provider]
kind = "ollama"

[provider.ollama]
model = "test"
base_url = "{url}"

[runtime]
auto_approve_tools = true
log_dir = {:?}
registry_dir = {:?}
agents_dir = {:?}

[tools]
enabled = ["bash", "read", "spawn"]

{extra}
"#,
            path("log"),
            path("reg"),
            path("agents"),
        );
        std::fs::write(&config, text).unwrap();
        Self { dir, config }
    }

    fn agent_cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-cli"));
        cmd.arg("--config")
            .arg(&self.config)
            .current_dir(self.dir.path())
            .env("HOME", self.dir.path())
            .env("NO_PROXY", "*")
            .env_remove("AGENT_CLI_CONFIG")
            .env("AGENT_CLI_ANCESTORS", "agent-MAIN");
        cmd
    }

    fn registry(&self) -> Vec<PathBuf> {
        match std::fs::read_dir(self.dir.path().join("reg")) {
            Ok(files) => files.map(|f| f.unwrap().path()).collect(),
            Err(_) => Vec::new(),
        }
    }

    fn start(&self, args: &[&str]) -> Sub {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(LIMIT)).unwrap();
        // The command, and with it our copy of the other end, is gone after
        // this statement.
        let process = self
            .agent_cli()
            .args(["serve", "--sub-agent", "--name", "sub-1"])
            .args(args)
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Sub {
            process,
            link: Some(BufReader::new(ours)),
        }
    }
}

struct Sub {
    process: Child,
    link: Option<BufReader<UnixStream>>,
}

impl Sub {
    fn send(&mut self, message: Value) {
        let stream = self.link.as_mut().unwrap().get_mut();
        stream.write_all(format!("{message}\n").as_bytes()).unwrap();
    }

    /// The next message, or `None` at the end of the connection.
    fn receive(&mut self) -> Option<Value> {
        let mut line = String::new();
        let read = self.link.as_mut().unwrap().read_line(&mut line).unwrap();
        (read > 0).then(|| serde_json::from_str(&line).unwrap())
    }

    fn hello(&mut self) -> Value {
        let hello = self.receive().expect("a first message");
        assert_eq!(hello["kind"], "hello", "{hello}");
        hello
    }

    fn run(&mut self, job: u64, text: &str) {
        self.send(json!({ "kind": "run", "job": job, "text": text }));
    }

    fn done(&mut self) -> (Value, String) {
        let done = self.receive().expect("the end of the job");
        assert_eq!(done["kind"], "done", "{done}");
        let text = done["text"].as_str().unwrap().to_string();
        (done["outcome"].clone(), text)
    }

    fn hang_up(&mut self) {
        self.link = None;
    }

    fn ended(&mut self) -> ExitStatus {
        let deadline = Instant::now() + LIMIT;
        while Instant::now() < deadline {
            if let Some(status) = self.process.try_wait().unwrap() {
                return status;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the sub-agent is still running");
    }
}

impl Drop for Sub {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn answered() -> Value {
    json!({ "result": "answered" })
}

/// The result the model was told for its latest tool call.
fn tool_result(model: &Model) -> String {
    let request = model.requests().pop().unwrap();
    let last = request["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "tool", "{request}");
    last["content"].as_str().unwrap().to_string()
}

#[test]
fn prompts_are_answered_over_the_link_until_it_closes() {
    let model = Model::start(vec![
        Turn::Says("first answer"),
        Turn::Refuses,
        Turn::Says("third answer"),
    ]);
    let home = Home::new(&model.url, "");
    let mut sub = home.start(&[]);
    let hello = sub.hello();
    assert_eq!(hello["pid"], sub.process.id());
    assert_eq!(hello["model"], "test");
    let id = hello["id"].as_str().unwrap();
    let entry = home.dir.path().join(format!("reg/{id}.json"));
    let entry: Value = serde_json::from_slice(&std::fs::read(entry).unwrap()).unwrap();
    assert_eq!(entry["name"], "sub-1");
    assert_eq!(entry["ancestors"], json!(["agent-MAIN"]));

    sub.run(1, "one");
    assert_eq!(sub.done(), (answered(), "first answer".to_string()));
    sub.run(2, "two");
    let (outcome, text) = sub.done();
    assert_eq!(outcome["result"], "failed");
    assert!(
        outcome["message"].as_str().unwrap().contains("401"),
        "{outcome}"
    );
    assert_eq!(text, "");
    sub.run(3, "three");
    assert_eq!(sub.done(), (answered(), "third answer".to_string()));

    let requests = model.requests();
    let last = requests[2]["messages"].to_string();
    for earlier in ["one", "first answer", "two", "three"] {
        assert!(last.contains(earlier), "{earlier} is not in {last}");
    }
    // It creates no agents, although the configuration has the tool.
    let tools = requests[0]["tools"].to_string();
    assert!(tools.contains("\"bash\""), "{tools}");
    assert!(!tools.contains("\"spawn\""), "{tools}");

    sub.hang_up();
    assert!(sub.ended().success());
    assert_eq!(home.registry(), Vec::<PathBuf>::new());
}

/// The configuration approves everything twice over. That is not the
/// sub-agent's to say.
#[test]
fn every_call_is_asked_about_unless_a_rule_denies_it() {
    let look = json!({ "command": "readlink /proc/self/fd/0; ls -l /proc/self/fd" });
    let model = Model::start(vec![
        Turn::Calls("bash", look.clone()),
        Turn::Says("looked"),
        Turn::Calls("bash", json!({ "command": "touch made" })),
        Turn::Says("not made"),
        Turn::Calls("bash", json!({ "command": "rm -rf x" })),
        Turn::Says("not removed"),
    ]);
    let rules = "[permissions]\nallow = [\"bash\"]\ndeny = [\"bash(rm:*)\"]\n";
    let home = Home::new(&model.url, rules);
    let mut sub = home.start(&["--auto-approve-tools"]);
    sub.hello();

    sub.run(1, "look");
    let ask = sub.receive().unwrap();
    assert_eq!(
        ask,
        json!({ "kind": "ask", "request": 1, "job": 1, "tool": "bash", "args": look })
    );
    sub.send(json!({ "kind": "answer", "request": 1, "approved": true }));
    assert_eq!(sub.done(), (answered(), "looked".to_string()));
    // The command cannot reach the link: stdin is empty, and no other
    // descriptor leads to a socket.
    let seen = tool_result(&model);
    assert!(seen.contains("/dev/null\\n"), "{seen}");
    assert!(!seen.contains("socket:"), "{seen}");

    sub.run(2, "make");
    assert_eq!(sub.receive().unwrap()["request"], 2);
    // An answer to an earlier question is none to this one.
    sub.send(json!({ "kind": "answer", "request": 1, "approved": true }));
    sub.send(json!({ "kind": "answer", "request": 2, "approved": false }));
    assert_eq!(sub.done(), (answered(), "not made".to_string()));
    assert_eq!(tool_result(&model), "user denied tool execution");
    assert!(!home.dir.path().join("made").exists());

    sub.run(3, "remove");
    assert_eq!(sub.done(), (answered(), "not removed".to_string()));
    assert!(tool_result(&model).starts_with("denied by permission rule"));
}

#[test]
fn a_cancelled_prompt_ends_and_the_next_one_runs() {
    let model = Model::start(vec![Turn::Stalls("half an ans"), Turn::Says("whole")]);
    let home = Home::new(&model.url, "");
    let mut sub = home.start(&[]);
    let id = sub.hello()["id"].as_str().unwrap().to_string();
    let log_dir = home.dir.path().join("log").join(id);
    sub.run(1, "one");
    wait_for(|| !model.requests().is_empty());
    sub.send(json!({ "kind": "cancel", "job": 1 }));
    let (outcome, text) = sub.done();
    assert_eq!(outcome, json!({ "result": "cancelled" }));
    assert!("half an ans".starts_with(&text), "{text}");
    sub.send(json!({ "kind": "cancel", "job": 1 }));
    sub.run(2, "two");
    assert_eq!(sub.done(), (answered(), "whole".to_string()));
    assert!(log_dir.exists());
}

#[test]
fn losing_the_link_refuses_the_open_question_and_ends_the_process() {
    let model = Model::start(vec![Turn::Calls(
        "bash",
        json!({ "command": "touch made" }),
    )]);
    let home = Home::new(&model.url, "");
    let mut sub = home.start(&[]);
    sub.hello();
    sub.run(1, "make");
    assert_eq!(sub.receive().unwrap()["kind"], "ask");
    sub.hang_up();
    assert!(sub.ended().success());
    assert!(!home.dir.path().join("made").exists());
    assert_eq!(home.registry(), Vec::<PathBuf>::new());
    assert_eq!(model.requests().len(), 1, "it did not go on after the no");
}

#[test]
fn an_unreadable_message_ends_it_too() {
    let home = Home::new("http://127.0.0.1:9", "");
    let mut sub = home.start(&[]);
    sub.hello();
    sub.send(json!({ "kind": "from_the_future" }));
    assert_eq!(sub.receive(), None);
    assert!(sub.ended().success());
}

/// Other agents see it and can stop it, but cannot give it work. Stopping it
/// in the middle of a prompt is not a cancellation: the link just ends.
#[test]
fn other_agents_can_stop_it_but_not_use_it() {
    let model = Model::start(vec![Turn::Stalls("half")]);
    let home = Home::new(&model.url, "");
    let mut sub = home.start(&[]);
    sub.hello();
    let sent = home.agent_cli().args(["send", "sub-1", "hello"]).output();
    let sent = sent.unwrap();
    assert!(!sent.status.success());
    let why = String::from_utf8_lossy(&sent.stderr);
    assert!(
        why.contains("this agent works for agent-MAIN; send to that agent"),
        "{why}"
    );
    sub.run(1, "one");
    wait_for(|| !model.requests().is_empty());
    let stopped = home.agent_cli().args(["stop", "sub-1"]).output().unwrap();
    assert!(stopped.status.success());
    assert_eq!(sub.receive(), None);
    assert!(sub.ended().success());
}

/// The main agent can disappear before the sub-agent has finished starting.
#[test]
fn a_slow_mcp_server_delays_neither_hello_nor_the_end() {
    let extra = r#"[mcp]
init_timeout_ms = 600000

[[mcp.servers]]
name = "slow"
command = "sh"
args = ["-c", "echo $$ > server.pid; exec sleep 600"]
"#;
    let home = Home::new("http://127.0.0.1:9", extra);
    let pid_file = home.dir.path().join("server.pid");
    let mut sub = home.start(&[]);
    sub.hello();
    let server = || std::fs::read_to_string(&pid_file).unwrap_or_default();
    wait_for(|| server().ends_with('\n'));
    let process = PathBuf::from(format!("/proc/{}", server().trim()));
    assert!(process.exists());
    sub.hang_up();
    assert!(sub.ended().success());
    wait_for(|| !process.exists());
}

/// The first prompt waits for the MCP servers. Cancelled meanwhile, it never
/// reaches the model, and the next one works.
#[test]
fn a_first_prompt_can_be_cancelled_while_an_mcp_server_connects() {
    let extra = r#"[mcp]
init_timeout_ms = 1500

[[mcp.servers]]
name = "slow"
command = "sleep"
args = ["600"]
"#;
    let model = Model::start(vec![Turn::Says("hello")]);
    let home = Home::new(&model.url, extra);
    let mut sub = home.start(&[]);
    sub.hello();
    sub.run(1, "not this one");
    sub.send(json!({ "kind": "cancel", "job": 1 }));
    let (outcome, _) = sub.done();
    assert_eq!(outcome["result"], "cancelled", "{outcome}");
    assert!(model.requests().is_empty());
    sub.run(2, "but this one");
    assert_eq!(sub.done(), (answered(), "hello".to_string()));
    sub.hang_up();
    assert!(sub.ended().success());
}

/// Blocked before it can notice anything, it still does not outlive its main
/// agent. Reading a pipe nobody writes to stands for whatever may block it.
#[test]
fn a_blocked_sub_agent_ends_after_its_main_agent() {
    let home = Home::new("http://127.0.0.1:9", "");
    let fifo = home.dir.path().join("role.md");
    let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(made.success());
    let mut sub = home.start(&["--persona", fifo.to_str().unwrap()]);
    std::thread::sleep(Duration::from_millis(300));
    assert!(sub.process.try_wait().unwrap().is_none(), "it is blocked");
    sub.hang_up();
    assert!(!sub.ended().success());
}

#[test]
fn without_a_link_it_does_not_start() {
    let home = Home::new("http://127.0.0.1:9", "");
    for stdin in [Stdio::null(), Stdio::piped()] {
        let process = home
            .agent_cli()
            .args(["serve", "--sub-agent"])
            .stdin(stdin)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let out = process.wait_with_output().unwrap();
        assert!(!out.status.success());
        let why = String::from_utf8_lossy(&out.stderr);
        assert!(why.contains("connection to a main agent"), "{why}");
    }
    assert_eq!(home.registry(), Vec::<PathBuf>::new());
}

#[test]
fn a_failed_start_gives_its_reason() {
    let home = Home::new("http://127.0.0.1:9", "");
    let mut sub = home.start(&["--persona", "/nonexistent/role.md"]);
    let expect_failure = |sub: &mut Sub, reason: &str| {
        let message = sub.receive().unwrap();
        assert_eq!(message["kind"], "start_failed", "{message}");
        let why = message["message"].as_str().unwrap();
        assert!(why.contains(reason), "{why}");
        assert_eq!(sub.receive(), None);
        assert!(!sub.ended().success());
    };
    expect_failure(&mut sub, "/nonexistent/role.md");

    // So does one that fails before anything else is known.
    std::fs::write(&home.config, "not toml").unwrap();
    expect_failure(&mut home.start(&[]), "toml");
}

/// A persona file named like the sub-agent is not picked up by accident.
#[test]
fn its_generated_name_selects_no_persona() {
    let model = Model::start(vec![Turn::Says("hi")]);
    let home = Home::new(&model.url, "");
    let agents = home.dir.path().join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    write_persona(&agents.join("sub-1.md"), "WRONG-ROLE");
    let mut sub = home.start(&[]);
    sub.hello();
    sub.run(1, "one");
    sub.done();
    let request = model.requests()[0].to_string();
    assert!(!request.contains("WRONG-ROLE"), "{request}");
}

fn write_persona(path: &Path, role: &str) {
    std::fs::write(path, format!("---\nrole: {role}\n---\n{role}\n")).unwrap();
}

fn wait_for(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !condition() {
        assert!(Instant::now() < deadline, "it never happened");
        std::thread::sleep(Duration::from_millis(20));
    }
}
