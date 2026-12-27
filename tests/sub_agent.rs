//! End-to-end tests of `serve --sub-agent`, with the test in the place of the
//! main agent: it holds the other end of the socket pair the process has as its
//! stdin. The provider is a local server that speaks the ollama protocol and
//! plays back what each test wants the model to say.
//!
//! The last part tests with the same means how the other starts end: early, by a
//! signal, or without an answer.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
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
    /// The text ends at the output limit, with this command to run if any.
    CutOff(&'static str, Option<&'static str>),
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
                let reason = match turn {
                    Turn::CutOff(..) => "length",
                    _ => "stop",
                };
                let (message, done) = match turn {
                    Turn::CutOff(text, command) => {
                        let calls = command.map(|command| {
                            json!({ "id": "c1", "function": {
                                "name": "bash", "arguments": { "command": command }
                            }})
                        });
                        let calls: Vec<_> = calls.into_iter().collect();
                        (json!({ "content": text, "tool_calls": calls }), true)
                    }
                    Turn::Says(text) => (json!({ "content": text }), true),
                    Turn::Calls(name, arguments) => {
                        let function = json!({ "name": name, "arguments": arguments });
                        let call = json!({ "id": "c1", "function": function });
                        (json!({ "content": "", "tool_calls": [call] }), true)
                    }
                    Turn::Stalls(text) => (json!({ "content": text }), false),
                    Turn::Refuses => continue,
                };
                let line = json!({ "message": message, "done": done, "done_reason": reason });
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
            .env("XDG_RUNTIME_DIR", self.dir.path())
            .env_remove("RUST_LOG")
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

/// `child`'s exit, which has to come within the limit.
fn exit_of(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + LIMIT;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    panic!("it is still running");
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
        exit_of(&mut self.process)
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
    let home = Home::new("http://127.0.0.1:9", SLOW_SERVER);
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

// --- Starts that end early, and `one-shot` ---

/// An MCP server that never answers and leaves its pid in `server.pid`.
const SLOW_SERVER: &str = r#"[mcp]
init_timeout_ms = 600000

[[mcp.servers]]
name = "slow"
command = "sh"
args = ["-c", "echo $$ > server.pid; exec sleep 600"]
"#;

fn send_signal(process: &Child, signal: libc::c_int) {
    // Safety: plain kill(2) on a child that has not been waited for.
    unsafe { libc::kill(process.id() as libc::pid_t, signal) };
}

impl Home {
    /// The process whose pid a script has written to `name`.
    fn process_of(&self, name: &str) -> PathBuf {
        let read = || std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default();
        wait_for(|| read().ends_with('\n'));
        PathBuf::from(format!("/proc/{}", read().trim()))
    }

    /// Start with pipes for all three streams.
    fn piped(&self, args: &[&str]) -> Child {
        self.agent_cli()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// As [`piped`](Self::piped), but nobody reads stdout. Closing it only after the
    /// start is too late for a command that has already printed.
    fn unread(&self, args: &[&str]) -> Child {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        self.agent_cli()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(writer)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Run a one-shot to its end: the exit code, stdout and stderr.
    fn one_shot(&self, args: &[&str]) -> (Option<i32>, String, String) {
        let mut process = self.piped(args);
        exit_of(&mut process);
        outcome(process)
    }
}

/// Exit code, stdout and stderr of a process that has ended.
fn outcome(process: Child) -> (Option<i32>, String, String) {
    let out = process.wait_with_output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (out.status.code(), text(&out.stdout), text(&out.stderr))
}

#[derive(Debug, Clone, Copy)]
enum End {
    Signal(libc::c_int),
    Stop,
}

const ENDS: [End; 4] = [
    End::Signal(libc::SIGTERM),
    End::Signal(libc::SIGINT),
    End::Signal(libc::SIGHUP),
    End::Stop,
];

/// End `process`, called `name`, while its MCP server connects, and look for
/// what it leaves behind.
fn end_while_connecting(home: &Home, process: &mut Child, name: &str, end: End) {
    let server = home.process_of("server.pid");
    assert!(server.exists());
    assert_eq!(home.registry().len(), 2, "its entry and its socket");
    match end {
        End::Signal(signal) => send_signal(process, signal),
        End::Stop => {
            let stopped = home.agent_cli().args(["stop", name]).output().unwrap();
            let said = String::from_utf8_lossy(&stopped.stdout).into_owned();
            assert!(said.starts_with("stopped: "), "{said}");
        }
    }
    assert_eq!(exit_of(process).code(), Some(0), "{name} {end:?}");
    assert_eq!(home.registry(), Vec::<PathBuf>::new(), "{name} {end:?}");
    wait_for(|| !server.exists());
}

#[test]
fn a_start_can_be_ended_while_an_mcp_server_connects() {
    for command in ["serve", "run"] {
        for end in ENDS {
            let home = Home::new("http://127.0.0.1:9", SLOW_SERVER);
            let mut process = home.piped(&[command, "--name", command]);
            end_while_connecting(&home, &mut process, command, end);
        }
    }
}

/// Its main agent asks it to end with a signal when the session does.
#[test]
fn a_sub_agent_can_be_ended_while_an_mcp_server_connects() {
    for end in ENDS {
        let home = Home::new("http://127.0.0.1:9", SLOW_SERVER);
        let mut sub = home.start(&[]);
        sub.hello();
        sub.run(1, "never begun");
        end_while_connecting(&home, &mut sub.process, "sub-1", end);
    }
}

#[test]
fn a_prompt_sent_to_a_start_that_is_given_up_is_answered() {
    for command in ["serve", "run"] {
        let model = Model::start(Vec::new());
        let home = Home::new(&model.url, SLOW_SERVER);
        let mut process = home.piped(&[command, "--name", command]);
        home.process_of("server.pid");
        let mut ask = home.piped(&["ask", command, "hello"]);
        // It has no sign of its own that the prompt was accepted.
        std::thread::sleep(Duration::from_millis(500));
        assert!(ask.try_wait().unwrap().is_none(), "it waits for an answer");
        send_signal(&process, libc::SIGTERM);
        assert_eq!(exit_of(&mut process).code(), Some(0));
        exit_of(&mut ask);
        let (code, stdout, stderr) = outcome(ask);
        assert_ne!(code, Some(0));
        let said = format!("{stdout}{stderr}");
        assert!(said.contains("the agent was cancelled"), "{said}");
        assert!(model.requests().is_empty(), "the model was not asked");
    }
}

#[test]
fn a_signal_ends_a_one_shot_and_cleans_up() {
    for (signal, name, code) in [
        (libc::SIGINT, "SIGINT", 130),
        (libc::SIGTERM, "SIGTERM", 143),
        (libc::SIGHUP, "SIGHUP", 129),
    ] {
        let stopped = format!("error: stopped by {name} before the answer was complete\n");

        // In the middle of the answer.
        let model = Model::start(vec![Turn::Stalls("half")]);
        let home = Home::new(&model.url, "");
        let mut process = home.piped(&["one-shot", "--quiet", "go"]);
        wait_for(|| !model.requests().is_empty());
        assert_eq!(home.registry().len(), 1);
        send_signal(&process, signal);
        exit_of(&mut process);
        let (got, stdout, stderr) = outcome(process);
        assert_eq!((got, stderr.as_str()), (Some(code), stopped.as_str()));
        assert!(["", "half\n"].contains(&stdout.as_str()), "{stdout:?}");
        assert_eq!(home.registry(), Vec::<PathBuf>::new());

        // While an MCP server connects.
        let home = Home::new("http://127.0.0.1:9", SLOW_SERVER);
        let mut process = home.piped(&["one-shot", "--quiet", "go"]);
        let server = home.process_of("server.pid");
        send_signal(&process, signal);
        exit_of(&mut process);
        assert_eq!(outcome(process), (Some(code), String::new(), stopped));
        assert_eq!(home.registry(), Vec::<PathBuf>::new());
        wait_for(|| !server.exists());
    }
}

/// As `nohup` starts it.
#[test]
fn an_ignored_sighup_stays_ignored() {
    let home = Home::new("http://127.0.0.1:9", "");
    for command in [&["serve"][..], &["run"]] {
        let mut cmd = home.agent_cli();
        cmd.args(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Safety: signal(2) may be called between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                Ok(())
            })
        };
        let mut process = cmd.spawn().unwrap();
        wait_for(|| home.registry().len() == 2);
        send_signal(&process, libc::SIGHUP);
        std::thread::sleep(Duration::from_millis(500));
        assert!(process.try_wait().unwrap().is_none(), "{command:?} ended");
        send_signal(&process, libc::SIGTERM);
        assert_eq!(exit_of(&mut process).code(), Some(0));
        assert_eq!(home.registry(), Vec::<PathBuf>::new());
    }
}

/// `codex exec` works on without anybody who reads its output.
#[test]
fn a_signal_to_a_one_shot_ends_the_program_it_runs() {
    let home = Home::new("http://127.0.0.1:9", "");
    let codex = home.dir.path().join("codex");
    let script = "#!/bin/sh\necho $$ > codex.pid\nexec sleep 600\n";
    std::fs::write(&codex, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&codex, mode).unwrap();
    let layer = home.dir.path().join("codex.toml");
    let text = format!("[provider.codex-cli]\nbin = {codex:?}\ntransport = \"items\"\n");
    std::fs::write(&layer, text).unwrap();
    let mut process = home.piped(&[
        "--config",
        layer.to_str().unwrap(),
        "--provider",
        "codex-cli",
        "one-shot",
        "go",
    ]);
    let codex = home.process_of("codex.pid");
    assert!(codex.exists());
    send_signal(&process, libc::SIGTERM);
    assert_eq!(exit_of(&mut process).code(), Some(143));
    wait_for(|| !codex.exists());
    assert_eq!(home.registry(), Vec::<PathBuf>::new());
}

/// As `agent-cli one-shot … | head -1`. The program goes on writing, whether it is
/// read or not: a process forked by another test can hold the reader for a moment,
/// and a single line would then be written without an error.
#[test]
fn a_one_shot_ends_when_nobody_reads_the_answer() {
    let home = Home::new("http://127.0.0.1:9", "");
    let codex = home.dir.path().join("codex");
    let script = r#"#!/bin/sh
say() { echo '{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"line"}}'; }
echo $$ > codex.pid
say
while [ ! -e go ]; do sleep 0.05; done
trap '' PIPE
while [ -e go ]; do say 2>/dev/null; sleep 0.05; done
"#;
    std::fs::write(&codex, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&codex, mode).unwrap();
    let layer = home.dir.path().join("codex.toml");
    let text = format!("[provider.codex-cli]\nbin = {codex:?}\ntransport = \"items\"\n");
    std::fs::write(&layer, text).unwrap();
    let mut process = home.piped(&[
        "--config",
        layer.to_str().unwrap(),
        "--provider",
        "codex-cli",
        "one-shot",
        "--quiet",
        "go",
    ]);
    let mut stdout = process.stdout.take().unwrap();
    stdout.read_exact(&mut [0; 4]).unwrap();
    let codex = home.process_of("codex.pid");
    assert!(codex.exists());
    drop(stdout);
    std::fs::write(home.dir.path().join("go"), "").unwrap();
    exit_of(&mut process);
    assert_eq!(outcome(process), (Some(141), String::new(), String::new()));
    assert_eq!(home.registry(), Vec::<PathBuf>::new());
    wait_for(|| !codex.exists());
}

#[test]
fn a_one_shot_without_readers_does_not_panic() {
    let model = Model::start(vec![Turn::Says("hi"), Turn::Refuses]);
    let home = Home::new(&model.url, "");
    let mut process = home.unread(&["one-shot", "--quiet", "go"]);
    exit_of(&mut process);
    assert_eq!(outcome(process), (Some(141), String::new(), String::new()));
    assert_eq!(home.registry(), Vec::<PathBuf>::new());

    let mut process = home.unread(&["one-shot", "--quiet", "go"]);
    drop(process.stderr.take());
    assert_eq!(exit_of(&mut process).code(), Some(1));
    assert_eq!(home.registry(), Vec::<PathBuf>::new());
}

/// As `agent-cli list | true`.
#[test]
fn a_command_that_prints_ends_quietly_when_nobody_reads_it() {
    let home = Home::new("http://127.0.0.1:9", "");
    for args in [
        &["list"][..],
        &["providers"],
        &["config", "path"],
        &["doctor"],
    ] {
        let mut process = home.unread(args);
        exit_of(&mut process);
        assert_eq!(
            outcome(process),
            (Some(141), String::new(), String::new()),
            "{args:?}"
        );
    }
    for args in [
        &["--provider", "zz", "one-shot", "x"][..],
        &["stop", "nobody"],
    ] {
        let mut process = home.unread(args);
        drop(process.stderr.take());
        assert_eq!(exit_of(&mut process).code(), Some(1), "{args:?}");
    }
}

#[test]
fn a_one_shot_that_reaches_the_iteration_limit_fails_and_says_so() {
    let call = || Turn::Calls("bash", json!({ "command": "true" }));
    let model = Model::start(vec![call(), call(), Turn::Says("too late")]);
    let home = Home::new(&model.url, "");
    let layer = home.dir.path().join("limit.toml");
    std::fs::write(&layer, "[runtime]\nmax_tool_iterations = 2\n").unwrap();
    let args = ["--config", layer.to_str().unwrap(), "one-shot", "--quiet"];
    let (code, stdout, stderr) = home.one_shot(&[&args[..], &["go"]].concat());
    assert_eq!(code, Some(1));
    assert!(!stdout.contains("too late"), "{stdout}");
    assert_eq!(
        stderr,
        "error: max tool-use iterations reached; the answer is incomplete \
         ([runtime] max_tool_iterations = 2)\n"
    );
    assert_eq!(home.registry(), Vec::<PathBuf>::new());
}

#[test]
fn a_quiet_one_shot_prints_the_answer_and_errors_only() {
    let turns = vec![Turn::Says("hi"), Turn::Says("hi"), Turn::Refuses];
    let model = Model::start(turns);
    let bad_server = "[[mcp.servers]]\nname = \"bad\"\ncommand = \"/nonexistent\"\n";
    let home = Home::new(&model.url, bad_server);
    let (code, stdout, stderr) = home.one_shot(&["one-shot", "hello"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "hi\n"));
    assert!(stderr.contains("mcp server 'bad' skipped"), "{stderr}");

    let quiet = ["one-shot", "--quiet", "hello"];
    let answer = (Some(0), "hi\n".to_string(), String::new());
    assert_eq!(home.one_shot(&quiet), answer);

    let (code, _, stderr) = home.one_shot(&quiet);
    assert_eq!(code, Some(1));
    assert!(
        stderr.contains("error: ") && stderr.contains("401"),
        "{stderr}"
    );
}

#[test]
fn a_one_shot_with_a_cut_off_answer_fails_and_says_so_on_stderr() {
    let notice = "[provider.ollama] length: the answer was cut off at the output limit \
                  or the end of the context window";
    let model = Model::start(vec![
        Turn::CutOff("so far", None),
        Turn::CutOff("first\n", Some("true")),
        Turn::Says("second"),
        Turn::CutOff("first\n", Some("true")),
        Turn::CutOff("second", None),
    ]);
    let home = Home::new(&model.url, "");
    let quiet = ["one-shot", "--quiet", "go"];
    let failed = |stdout: &str, before: &str| {
        let stderr = format!("{before}error: {notice}\n");
        (Some(1), stdout.to_string(), stderr)
    };
    assert_eq!(home.one_shot(&quiet), failed("so far\n", ""));
    // The call in the first answer is complete, so the second one counts.
    let warning = format!("warning: {notice}\n");
    let answered = (Some(0), "first\nsecond\n".to_string(), warning.clone());
    assert_eq!(home.one_shot(&quiet), answered);
    assert_eq!(home.one_shot(&quiet), failed("first\nsecond\n", &warning));
    let sent = model.requests()[2]["messages"].to_string();
    assert!(
        sent.contains("first") && !sent.contains("cut off"),
        "{sent}"
    );
}

#[test]
fn whoever_asked_learns_that_the_answer_was_cut_off() {
    let model = Model::start(vec![Turn::CutOff("so far", None)]);
    let home = Home::new(&model.url, "");
    let mut serve = home.piped(&["serve", "--name", "peer"]);
    wait_for(|| home.registry().len() == 2);
    let (code, stdout, stderr) = home.one_shot(&["ask", "peer", "hello"]);
    assert_eq!((code, stdout.as_str()), (Some(1), ""));
    assert!(
        stderr.contains("the turn failed: [provider.ollama] length: ")
            && stderr.contains("partial answer:\nso far"),
        "{stderr}"
    );
    send_signal(&serve, libc::SIGTERM);
    exit_of(&mut serve);
}

/// The turn went on after the cut and ended well.
#[test]
fn whoever_asked_learns_that_an_answer_on_the_way_was_cut_off() {
    let model = Model::start(vec![
        Turn::CutOff("first\n", Some("true")),
        Turn::Says("second"),
        Turn::Says("third"),
    ]);
    let home = Home::new(&model.url, "");
    let mut serve = home.piped(&["serve", "--name", "peer"]);
    wait_for(|| home.registry().len() == 2);
    let first = home.one_shot(&["ask", "peer", "hello"]);
    let next = home.one_shot(&["ask", "peer", "hello"]);
    send_signal(&serve, libc::SIGTERM);
    exit_of(&mut serve);
    let warning = "warning: [provider.ollama] length: the answer was cut off at the output \
                   limit or the end of the context window\n";
    assert_eq!(first, (Some(0), "first\n\nsecond\n".into(), warning.into()));
    assert_eq!(next, (Some(0), "third\n".into(), String::new()));
}

/// What `one-shot --help` says about the registry.
#[test]
fn a_one_shot_has_an_entry_that_is_not_listed() {
    let model = Model::start(vec![Turn::Stalls("half")]);
    let home = Home::new(&model.url, "");
    let mut process = home.piped(&["one-shot", "--name", "once", "go"]);
    wait_for(|| !model.requests().is_empty());
    assert_eq!(home.registry().len(), 1);
    let run = |args: &[&str]| {
        let out = home.agent_cli().args(args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert_eq!(run(&["list"]), "no agents running.\n");
    assert_eq!(home.registry().len(), 1, "it stays until the end");
    send_signal(&process, libc::SIGTERM);
    exit_of(&mut process);
    let help = run(&["one-shot", "--help"]);
    let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(help.contains("enters itself into the registry"), "{help}");
    assert!(!help.contains("no registry entry"), "{help}");
}

#[test]
fn background_answers_with_piped_input() {
    let home = Home::new("http://127.0.0.1:9", "");
    let mut process = home.piped(&["run"]);
    let mut stdin = process.stdin.take().unwrap();
    stdin.write_all(b"/background\n/bg now\n/quit\n").unwrap();
    assert_eq!(exit_of(&mut process).code(), Some(0));
    let (_, _, stderr) = outcome(process);
    let answer = "[background] nothing to hand over: no turn is running";
    assert_eq!(stderr.matches(answer).count(), 2, "{stderr}");
}

// --- The command a tool runs when the process ends ---

/// Leaves its pid in `command.pid`, does not listen to SIGTERM, and has an
/// orphan that holds its output.
const DEAF_COMMAND: &str = "trap '' TERM; (sleep 3; touch late) & \
    (sh -c 'echo $$ > orphan.pid; exec sleep 600' &); \
    echo $$ > command.pid; while sleep 0.1; do :; done";

fn runs(process: &Path) -> bool {
    let stat = std::fs::read_to_string(process.join("stat")).unwrap_or_default();
    stat.rsplit_once(')')
        .is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z'))
}

fn calls_the_deaf_command() -> Model {
    let call = json!({ "command": DEAF_COMMAND, "timeout_ms": 600_000 });
    Model::start(vec![Turn::Calls("bash", call)])
}

/// Call `end`, and look for the command as soon as `gone` says that the process
/// is.
fn ends_with_its_command(home: &Home, what: &str, end: impl FnOnce(), gone: impl FnOnce()) {
    let command = home.process_of("command.pid");
    let orphan = home.process_of("orphan.pid");
    assert!(runs(&command) && runs(&orphan), "{what}");
    let begun = Instant::now();
    end();
    gone();
    assert!(begun.elapsed() < Duration::from_secs(3), "{what}");
    assert!(!runs(&command), "{what}: the command runs on");
    assert!(!runs(&orphan), "{what}: the orphan runs on");
    assert_eq!(home.registry(), Vec::<PathBuf>::new(), "{what}");
    std::thread::sleep(Duration::from_millis(3_200).saturating_sub(begun.elapsed()));
    assert!(!home.dir.path().join("late").exists(), "{what}");
}

#[test]
fn a_process_that_is_ended_ends_the_command_it_runs() {
    let one = |command: &'static str, end: End| {
        let what = format!("{command} {end:?}");
        let model = calls_the_deaf_command();
        let home = Home::new(&model.url, "");
        let mut process = match command {
            "one-shot" => home.piped(&["one-shot", "go"]),
            _ => home.piped(&[command, "--name", "it"]),
        };
        if command == "serve" {
            wait_for(|| home.registry().len() == 2);
            let sent = home.agent_cli().args(["send", "it", "go"]).output();
            assert!(sent.unwrap().status.success());
        } else if command == "run" {
            process.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        }
        let pid = process.id() as libc::pid_t;
        let end = || match end {
            End::Signal(signal) => {
                // Safety: plain kill(2) on a child that has not been waited for.
                unsafe { libc::kill(pid, signal) };
                std::thread::sleep(Duration::from_millis(50));
                unsafe { libc::kill(pid, signal) };
                unsafe { libc::kill(pid, libc::SIGHUP) };
            }
            End::Stop => {
                home.agent_cli().args(["stop", "it"]).output().unwrap();
            }
        };
        let gone = || {
            exit_of(&mut process);
        };
        ends_with_its_command(&home, &what, end, gone);
    };
    std::thread::scope(|scope| {
        for command in ["one-shot", "serve", "run"] {
            for end in ENDS {
                // Nobody can reach a one-shot.
                if (command, matches!(end, End::Stop)) != ("one-shot", true) {
                    scope.spawn(move || one(command, end));
                }
            }
        }
    });
}

/// The outer one kills the inner one before the inner one's command has ended.
#[test]
fn a_nested_one_shot_leaves_no_registry_entry() {
    let program = env!("CARGO_BIN_EXE_agent-cli");
    let inner = format!("'{program}' --config config.toml one-shot go");
    let deaf = "trap '' TERM; echo $$ > command.pid; while sleep 0.1; do :; done";
    let deaf = json!({ "command": deaf, "timeout_ms": 600_000 });
    let model = Model::start(vec![
        Turn::Calls("bash", json!({ "command": inner })),
        Turn::Calls("bash", deaf),
    ]);
    let home = Home::new(&model.url, "");
    let mut outer = home.piped(&["one-shot", "go"]);
    let command = home.process_of("command.pid");
    assert_eq!(home.registry().len(), 2);
    send_signal(&outer, libc::SIGTERM);
    assert_eq!(exit_of(&mut outer).code(), Some(143));
    wait_for(|| !runs(&command));
    assert_eq!(home.registry(), Vec::<PathBuf>::new());
}

#[test]
fn a_sub_agent_that_loses_its_link_ends_the_command_it_runs() {
    let model = calls_the_deaf_command();
    let home = Home::new(&model.url, "");
    let mut sub = home.start(&[]);
    sub.hello();
    sub.run(1, "go");
    let ask = sub.receive().expect("a question");
    sub.send(json!({ "kind": "answer", "request": ask["request"], "approved": true }));
    home.process_of("command.pid");
    let Sub { process, link } = &mut sub;
    let gone = || {
        exit_of(process);
    };
    ends_with_its_command(&home, "sub-agent", || *link = None, gone);
}

#[test]
fn a_detached_agent_ends_the_command_it_runs() {
    let model = calls_the_deaf_command();
    let home = Home::new(&model.url, "");
    let run = |args: &[&str]| {
        let out = home.agent_cli().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}");
    };
    run(&["spawn", "--name", "it"]);
    run(&["send", "it", "go"]);
    let gone = || wait_for(|| home.registry().is_empty());
    ends_with_its_command(&home, "detached", || run(&["stop", "it"]), gone);
}
