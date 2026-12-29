use super::call::{cancel_tool_results, BROKEN_OFF_TOOL_OUTPUT};
use super::hosted::{NOT_STARTED_TOOL_OUTPUT, WITHDRAWN_TOOL_OUTPUT};
use super::*;
use futures::stream::StreamExt;
use serde_json::Value;
use std::path::PathBuf;
use tokio::sync::{mpsc, oneshot, Notify};

use crate::ai::testing::MockProvider;
use crate::ai::{HostedResult, ProviderEvent};
use crate::config::Config;
use crate::ipc::IpcMessage;
use crate::persona::Persona;
use crate::tools::ToolRegistry;

/// Verify the read→LLM feedback path: a `read` tool call returns the file
/// content as the `AgentEvent::ToolResult` output. Combined with the
/// tool-use cycle test below (which proves `process_turn()` pushes each
/// `ToolResult` into `self.history` and re-sends history on the next
/// provider call), this confirms the read file content reaches the LLM.
#[tokio::test]
async fn read_tool_result_carries_file_content() {
    use std::io::Write;
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(b"READABLE_MARKER_42\n").unwrap();
    let path = tmp.path().to_str().unwrap().to_string();

    let scripts = vec![
        vec![
            ProviderEvent::ToolUse {
                id: "call-1".into(),
                name: "read".into(),
                args: serde_json::json!({ "file_path": path }),
            },
            ProviderEvent::Done,
        ],
        vec![ProviderEvent::Done],
    ];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = build_test_agent(scripts, history);
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::UserPrompt("read it".into()))
        .await
        .unwrap();

    let mut saw_read_result = false;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::ToolResult { name, ok, output } if name == "read" => {
                assert!(ok, "read tool failed: {output}");
                assert!(
                    output.contains("READABLE_MARKER_42"),
                    "read content not in tool result: {output}"
                );
                saw_read_result = true;
            }
            AgentEvent::Done => break,
            _ => {}
        }
    }
    assert!(saw_read_result, "read ToolResult event never arrived");

    drop(in_tx);
    let _ = handle.await;
}

// --- Cancellation (Esc during a turn) ---

#[test]
fn cancel_tool_results_fills_every_unresolved_call() {
    let unresolved = vec![
        (
            "call-1".to_string(),
            "bash".to_string(),
            serde_json::json!({}),
        ),
        (
            "call-2".to_string(),
            "read".to_string(),
            serde_json::json!({}),
        ),
    ];
    let msgs = cancel_tool_results(&unresolved);
    assert_eq!(msgs.len(), 2);
    for (msg, (id, _, _)) in msgs.iter().zip(unresolved.iter()) {
        match msg {
            Message::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                assert_eq!(tool_use_id, id);
                assert_eq!(content, "cancelled by user");
                assert!(is_error);
            }
            other => panic!("expected a ToolResult, got {other:?}"),
        }
    }
}

#[test]
fn cancel_tool_results_on_empty_input_is_empty() {
    assert!(cancel_tool_results(&[]).is_empty());
}

#[tokio::test]
async fn cancelled_token_resolves_even_when_raised_before_the_await() {
    let token = CancelToken::default();
    assert!(!token.is_cancelled());
    token.cancel();
    assert!(token.is_cancelled());
    tokio::time::timeout(std::time::Duration::from_secs(1), token.cancelled())
        .await
        .expect("cancelled() must resolve immediately when already cancelled");
    token.reset();
    assert!(!token.is_cancelled());
}

/// Cancelling while a tool is running abandons the invocation, gives the
/// call a `cancelled by user` result (so the history stays a valid request),
/// and ends the turn with exactly one `Done`.
#[tokio::test]
async fn cancel_during_tool_call_ends_turn_with_well_formed_history() {
    let scripts = vec![vec![
        ProviderEvent::ToolUse {
            id: "call-1".into(),
            name: "bash".into(),
            args: serde_json::json!({ "command": "sleep 20" }),
        },
        ProviderEvent::Done,
    ]];
    let mut agent = build_test_agent(
        scripts,
        Agent::build_initial_history(&Persona::builtin_default()),
    );
    agent.history.push(Message::User {
        content: "run it".into(),
    });
    let token = agent.cancel.clone();

    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);
    // Cancel as soon as the tool call starts, then collect the rest.
    let collector = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(ev) = ev_rx.recv().await {
            let is_tool_call = matches!(ev, AgentEvent::ToolCall { .. });
            let is_done = matches!(ev, AgentEvent::Done);
            events.push(ev);
            if is_tool_call {
                token.cancel();
            }
            if is_done {
                break;
            }
        }
        events
    });

    let started = std::time::Instant::now();
    let mut inbox = Inbox::new(mpsc::channel(1).1);
    agent
        .process_turn(&ev_tx, None, 1, &mut inbox)
        .await
        .unwrap();
    let elapsed = started.elapsed();
    drop(ev_tx);
    let events = collector.await.unwrap();

    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "the running tool should be abandoned, not awaited (took {elapsed:?})"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::Done))
            .count(),
        1,
        "a cancelled turn emits exactly one Done"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolResult { ok: false, output, .. } if output == "cancelled by user"
        )),
        "the abandoned call should report a cancelled tool result: {events:?}"
    );

    // Every tool call of the assistant message has a matching result.
    let calls: Vec<String> = agent
        .history
        .iter()
        .flat_map(|m| match m {
            Message::Assistant { tool_calls, .. } => {
                tool_calls.iter().map(|c| c.id.clone()).collect()
            }
            _ => Vec::new(),
        })
        .collect();
    let results: Vec<String> = agent
        .history
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, vec!["call-1".to_string()]);
    assert_eq!(results, calls, "each tool call must have a result");
}

/// A cancellation raised while the agent is idle (e.g. `/cancel` typed at
/// the prompt) must not cancel the next turn.
#[tokio::test]
async fn cancel_raised_while_idle_does_not_cancel_the_next_turn() {
    let scripts = vec![vec![
        ProviderEvent::Text {
            delta: "answer".into(),
        },
        ProviderEvent::Done,
    ]];
    let mut agent = build_test_agent(
        scripts,
        Agent::build_initial_history(&Persona::builtin_default()),
    );
    agent.history.push(Message::User {
        content: "hello".into(),
    });
    agent.cancel.cancel();

    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);
    let mut inbox = Inbox::new(mpsc::channel(1).1);
    agent
        .process_turn(&ev_tx, None, 1, &mut inbox)
        .await
        .unwrap();
    drop(ev_tx);

    let mut text = String::new();
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::Text { delta } => text.push_str(&delta),
            AgentEvent::Info { message } => {
                assert_ne!(
                    message, "cancelled by user",
                    "the turn must not be cancelled"
                )
            }
            _ => {}
        }
    }
    assert_eq!(text, "answer");
    assert!(
        !agent.cancel.is_cancelled(),
        "the turn start clears the flag"
    );
}

// --- Turn boundary (progress indicator) ---

#[tokio::test]
async fn a_turn_opens_with_exactly_one_turn_start_event() {
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = build_test_agent(
        vec![vec![
            ProviderEvent::Text {
                delta: "answer".into(),
            },
            ProviderEvent::Done,
        ]],
        history,
    );
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::UserPrompt("what is this?".into()))
        .await
        .unwrap();

    // The first event of the turn, and exactly one per turn.
    let first = ev_rx.recv().await.expect("an event is expected");
    assert!(
        matches!(first, AgentEvent::TurnStart),
        "TurnStart must come first, got {first:?}"
    );
    let mut starts = 0;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::TurnStart => starts += 1,
            AgentEvent::Done => break,
            _ => {}
        }
    }
    assert_eq!(starts, 0, "exactly one TurnStart per turn");

    drop(in_tx);
    let _ = handle.await;
}

/// History compaction at the start of a peer's turn shrinks the history
/// below the prompt's former index. The reply must still be the turn's own
/// answer — before, the reply slice panicked, the agent loop ended without
/// a word, and every later prompt was acknowledged and never processed.
#[tokio::test]
async fn a_turn_whose_history_was_compacted_still_replies() {
    let mut history = Agent::build_initial_history(&Persona::builtin_default());
    for i in 0..20 {
        history.push(Message::User {
            content: format!("question {i} {}", "x".repeat(2000)),
        });
        history.push(Message::Assistant {
            content: format!("answer {i} {}", "y".repeat(2000)),
            tool_calls: vec![],
            reasoning_content: Default::default(),
        });
    }
    let mut agent = build_test_agent(
        vec![
            vec![
                ProviderEvent::Text {
                    delta: "a summary".into(),
                },
                ProviderEvent::Done,
            ],
            vec![
                ProviderEvent::Text {
                    delta: "the reply".into(),
                },
                ProviderEvent::Done,
            ],
        ],
        history,
    );
    agent.config.history.enabled = true;
    agent.config.history.max_context_tokens = 1000;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("reply.sock");
    let mut server = crate::ipc::server::IpcServer::bind(socket.clone())
        .await
        .unwrap();
    let mut replies = server.take_rx().unwrap();
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(256);
    tokio::spawn(async move { while ev_rx.recv().await.is_some() {} });
    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: None,
            text: "go".into(),
            reply_to: Some(socket),
        })
        .await
        .unwrap();
    let reply = tokio::time::timeout(std::time::Duration::from_secs(5), replies.recv())
        .await
        .expect("a reply arrives");
    match reply {
        Some(crate::ipc::IpcMessage::PromptReply { text, .. }) => {
            assert_eq!(text, "the reply")
        }
        other => panic!("unexpected reply: {other:?}"),
    }
    drop(in_tx);
    handle.await.expect("the agent loop did not panic").unwrap();
}

/// A long session compacts many times. The summaries earlier compactions
/// left behind are history, not the persona: a later compaction folds or
/// drops them, so the history comes back under the budget instead of
/// growing one summary per compaction past the provider's window.
#[tokio::test]
async fn earlier_summaries_do_not_pin_the_history_over_budget() {
    let mut history = vec![Message::System {
        content: "persona".into(),
    }];
    for i in 0..40 {
        history.push(Message::System {
            content: format!(
                "{}{} earlier message(s)]\n{}",
                crate::history::SUMMARY_LEAD,
                i + 1,
                "x".repeat(400)
            ),
        });
    }
    for i in 0..6 {
        history.push(Message::User {
            content: format!("u{i}"),
        });
    }
    // The summarizer answers nothing: the drop pass alone must suffice.
    let mut agent = build_test_agent(vec![vec![ProviderEvent::Done]], history);
    agent.config.history.enabled = true;
    agent.config.history.max_context_tokens = 1000;
    assert!(crate::history::estimate_tokens(&agent.history) > 1000);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(64);
    tokio::spawn(async move { while ev_rx.recv().await.is_some() {} });
    agent.maybe_compact_history(&ev_tx).await;
    assert!(crate::history::estimate_tokens(&agent.history) <= 1000);
    assert!(matches!(
        &agent.history[0],
        Message::System { content } if content == "persona"
    ));
}

fn build_test_agent(scripts: Vec<Vec<ProviderEvent>>, history: Vec<Message>) -> Agent {
    build_test_agent_with_cancel(scripts, history).0
}

fn build_test_agent_with_cancel(
    scripts: Vec<Vec<ProviderEvent>>,
    history: Vec<Message>,
) -> (Agent, Arc<CancelToken>) {
    let cfg: Config = toml::from_str(crate::config::tests::tests_default_config()).unwrap();
    let tools = ToolRegistry::build(&cfg, None, None);
    let cancel = Arc::new(CancelToken::default());
    let agent = Agent {
        id: AgentId::new(),
        group: None,
        persona: Persona::builtin_default(),
        provider: Box::new(MockProvider::new(scripts)),
        tools,
        ancestors: Vec::new(),
        config: cfg,
        config_source: crate::config::ConfigSource::default(),
        registry_dir: PathBuf::from("/tmp/agent-cli-tests"),
        log: None,
        auto_approve: Arc::new(AtomicBool::new(true)),
        permissions: Arc::new(crate::permissions::Ruleset::default()),
        cancel: cancel.clone(),
        stopping: Arc::new(AtomicBool::new(false)),
        exit_when_idle: false,
        approval_tx: None,
        to_main: None,
        history,
        outcome: TurnOutcome::Answered,
        cut_off: Vec::new(),
    };
    (agent, cancel)
}

// --- Cancelling before the start ---

/// One provider call of a [`StepProvider`].
enum Step {
    /// The whole answer.
    Answer(Vec<ProviderEvent>),
    /// These events, then nothing: an answer that is still being written.
    Unfinished(Vec<ProviderEvent>),
    /// The response headers never arrive.
    Silent,
    /// The request itself fails.
    Refused(&'static str),
    /// What the test sends, when it sends it: a backend with an agent loop
    /// of its own, whose requests do not stand alone.
    Live(mpsc::UnboundedReceiver<ProviderEvent>),
}

/// Plays its steps and records the messages of every call.
#[derive(Clone, Default)]
struct StepProvider {
    steps: Arc<std::sync::Mutex<std::collections::VecDeque<Step>>>,
    calls: Arc<std::sync::Mutex<Vec<Vec<Message>>>>,
    called: Arc<Notify>,
    /// The number of calls made before each `reset_conversation`.
    resets: Arc<std::sync::Mutex<Vec<usize>>>,
    /// The number of calls made before each `begin_turn`.
    turns: Arc<std::sync::Mutex<Vec<usize>>>,
    own_loop: bool,
}

impl StepProvider {
    fn new(steps: Vec<Step>) -> Self {
        Self {
            own_loop: steps.iter().any(|s| matches!(s, Step::Live(_))),
            steps: Arc::new(std::sync::Mutex::new(steps.into())),
            ..Self::default()
        }
    }

    fn calls(&self) -> Vec<Vec<Message>> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Provider for StepProvider {
    fn name(&self) -> &str {
        "steps"
    }
    fn capabilities(&self) -> crate::ai::Capabilities {
        Default::default()
    }
    fn model(&self) -> &str {
        "steps"
    }
    fn turn_can_move(&self) -> bool {
        !self.own_loop
    }
    fn begin_turn(&self) {
        let calls = self.calls.lock().unwrap().len();
        self.turns.lock().unwrap().push(calls);
    }
    async fn reset_conversation(&self) {
        let calls = self.calls.lock().unwrap().len();
        self.resets.lock().unwrap().push(calls);
    }
    async fn complete_stream(
        &self,
        messages: &[Message],
        _tools: &[crate::ai::ToolSpec],
    ) -> Result<crate::ai::EventStream<'_>> {
        self.calls.lock().unwrap().push(messages.to_vec());
        let step = self.steps.lock().unwrap().pop_front();
        self.called.notify_one();
        match step {
            Some(Step::Answer(events)) => Ok(Box::pin(futures::stream::iter(events))),
            Some(Step::Unfinished(events)) => Ok(Box::pin(
                futures::stream::iter(events).chain(futures::stream::pending()),
            )),
            Some(Step::Live(mut rx)) => Ok(Box::pin(futures::stream::poll_fn(move |cx| {
                rx.poll_recv(cx)
            }))),
            Some(Step::Silent) => std::future::pending().await,
            Some(Step::Refused(why)) => Err(crate::error::AppError::Other(why.into())),
            None => Ok(Box::pin(futures::stream::iter([ProviderEvent::Done]))),
        }
    }
}

fn text(delta: &str) -> ProviderEvent {
    ProviderEvent::Text {
        delta: delta.into(),
    }
}

fn bash(id: &str, command: &str) -> ProviderEvent {
    ProviderEvent::ToolUse {
        id: id.into(),
        name: "bash".into(),
        args: serde_json::json!({ "command": command }),
    }
}

/// Every tool call has exactly one result behind it, and no result lacks
/// its call: what the providers require of a request.
fn assert_valid_request(messages: &[Message]) {
    let mut open: Vec<String> = Vec::new();
    for m in messages {
        match m {
            Message::ToolResult { tool_use_id, .. } => {
                let at = open.iter().position(|id| id == tool_use_id);
                open.remove(at.expect("a result without its call"));
            }
            other => {
                assert!(open.is_empty(), "calls without a result: {open:?}");
                if let Message::Assistant { tool_calls, .. } = other {
                    open = tool_calls.iter().map(|c| c.id.clone()).collect();
                }
            }
        }
    }
    assert!(open.is_empty(), "calls without a result: {open:?}");
}

/// A running agent with everything a test of its turns needs.
struct TurnRig {
    provider: StepProvider,
    cancel: Arc<CancelToken>,
    input: mpsc::Sender<AgentInput>,
    events: mpsc::Receiver<AgentEvent>,
    approvals: mpsc::Receiver<ApprovalRequest>,
    dir: tempfile::TempDir,
    _task: tokio::task::JoinHandle<Result<()>>,
}

fn turn_rig(steps: Vec<Step>, auto_approve: bool) -> TurnRig {
    turn_rig_with(steps, auto_approve, 256, |_| {})
}

fn turn_rig_with(
    steps: Vec<Step>,
    auto_approve: bool,
    event_capacity: usize,
    set_up: impl FnOnce(&mut Agent),
) -> TurnRig {
    let provider = StepProvider::new(steps);
    let (mut agent, cancel) = build_test_agent_with_cancel(
        Vec::new(),
        Agent::build_initial_history(&Persona::builtin_default()),
    );
    let (approval_tx, approvals) = mpsc::channel(8);
    agent.provider = Box::new(provider.clone());
    agent.approval_tx = Some(approval_tx);
    agent.auto_approve = Arc::new(AtomicBool::new(auto_approve));
    set_up(&mut agent);
    let (input, in_rx) = mpsc::channel(8);
    let (ev_tx, events) = mpsc::channel(event_capacity);
    TurnRig {
        provider,
        cancel,
        input,
        events,
        approvals,
        dir: tempfile::tempdir().unwrap(),
        _task: tokio::spawn(agent.run(in_rx, ev_tx)),
    }
}

impl TurnRig {
    async fn ask(&self, prompt: &str) {
        self.input
            .send(AgentInput::UserPrompt(prompt.into()))
            .await
            .unwrap();
    }

    /// The events up to and including the next `Done`.
    async fn turn(&mut self) -> Vec<AgentEvent> {
        let mut seen = Vec::new();
        loop {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(20), self.events.recv())
                .await
                .expect("the turn ends")
                .expect("the agent runs");
            let done = matches!(ev, AgentEvent::Done);
            seen.push(ev);
            if done {
                return seen;
            }
        }
    }

    /// Wait for an event that `f` accepts.
    async fn until(&mut self, f: impl Fn(&AgentEvent) -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while !f(&self.events.recv().await.expect("the agent runs")) {}
        })
        .await
        .expect("the event arrives");
    }

    /// The history as the next request shows it.
    async fn next_request(&mut self) -> Vec<Message> {
        self.ask("next").await;
        self.turn().await;
        let messages = self.provider.calls().pop().unwrap();
        assert_valid_request(&messages);
        messages
    }
}

fn texts(messages: &[Message]) -> String {
    format!("{messages:?}")
}

fn dones(events: &[AgentEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, AgentEvent::Done))
        .count()
}

#[tokio::test]
async fn turns_cancelled_before_they_begin_ask_nothing_and_later_ones_run() {
    let mut rig = turn_rig(
        vec![Step::Answer(vec![text("later"), ProviderEvent::Done])],
        true,
    );
    // Esc came while turns 1 and 2 were still on their way.
    rig.cancel.cancel_own(2);
    rig.ask("one").await;
    rig.ask("two").await;
    for _ in 0..2 {
        let events = rig.turn().await;
        assert!(matches!(events[0], AgentEvent::TurnStart));
        assert_eq!(dones(&events), 1);
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::Text { .. })));
    }
    assert!(rig.provider.calls().is_empty(), "nothing was asked");
    // Only now: it would be asked about before the line above looks.
    rig.input
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: None,
            text: "from a peer".into(),
            reply_to: None,
        })
        .await
        .unwrap();
    let peer = rig.turn().await;
    assert!(peer
        .iter()
        .any(|e| matches!(e, AgentEvent::Text { delta } if delta == "later")));
    rig.next_request().await;
    assert_eq!(rig.provider.calls().len(), 2);
}

#[tokio::test]
async fn a_cancel_does_not_wait_for_the_response_headers() {
    let mut rig = turn_rig(vec![Step::Silent], true);
    rig.ask("one").await;
    rig.provider.called.notified().await;
    rig.cancel.cancel_own(1);
    assert_eq!(dones(&rig.turn().await), 1);
    rig.next_request().await;
}

// --- Calls of a backend that runs its own agent loop ---

/// A rig whose first turn is played by the test through the sender.
async fn hosted_rig(
    auto_approve: bool,
    set_up: impl FnOnce(&mut Agent),
) -> (TurnRig, mpsc::UnboundedSender<ProviderEvent>) {
    let (backend, events) = mpsc::unbounded_channel();
    let rig = turn_rig_with(vec![Step::Live(events)], auto_approve, 256, set_up);
    rig.ask("go").await;
    (rig, backend)
}

fn host(
    backend: &mpsc::UnboundedSender<ProviderEvent>,
    name: &str,
    args: Value,
) -> oneshot::Receiver<HostedResult> {
    let (reply, answer) = oneshot::channel();
    backend
        .send(ProviderEvent::HostedCall {
            name: name.into(),
            args,
            reply,
        })
        .unwrap();
    answer
}

fn host_bash(
    backend: &mpsc::UnboundedSender<ProviderEvent>,
    command: &str,
) -> oneshot::Receiver<HostedResult> {
    host(backend, "bash", serde_json::json!({ "command": command }))
}

async fn within<T>(what: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(20), what)
        .await
        .expect("it happens in time")
}

/// What `bash` printed, or the text of a result that is not its own.
fn printed(output: &str) -> String {
    match serde_json::from_str::<Value>(output) {
        Ok(out) => out["stdout"].as_str().unwrap().trim_end().to_string(),
        Err(_) => output.to_string(),
    }
}

fn is_call(e: &AgentEvent) -> bool {
    matches!(e, AgentEvent::ToolCall { .. })
}

fn outputs(events: &[AgentEvent]) -> Vec<(bool, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolResult { ok, output, .. } => Some((*ok, printed(output))),
            _ => None,
        })
        .collect()
}

/// The turn's part of a valid history, one line per message.
fn outline(messages: &[Message]) -> Vec<String> {
    assert_valid_request(messages);
    messages
        .iter()
        .filter_map(|m| match m {
            Message::System { .. } => None,
            Message::User { content } => Some(format!("user {content}")),
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                assert!(tool_calls.iter().all(|c| c.arguments.is_object()));
                let names: Vec<_> = tool_calls.iter().map(|c| c.name.as_str()).collect();
                Some(format!("assistant {content}[{}]", names.join(",")))
            }
            Message::ToolResult {
                content, is_error, ..
            } => Some(format!(
                "{} {}",
                if *is_error { "error" } else { "ok" },
                printed(content)
            )),
        })
        .collect()
}

#[tokio::test]
async fn a_hosted_call_runs_inside_the_answer() {
    let (mut rig, backend) = hosted_rig(true, |_| {}).await;
    backend.send(text("before")).unwrap();
    let answer = within(host_bash(&backend, "echo hi")).await.unwrap();
    assert_eq!(
        (printed(&answer.content).as_str(), answer.is_error),
        ("hi", false)
    );
    backend.send(text("after")).unwrap();
    backend.send(ProviderEvent::Done).unwrap();
    let events = rig.turn().await;
    let order: Vec<_> = events
        .iter()
        .map(|e| match e {
            AgentEvent::TurnStart => "start",
            AgentEvent::Text { delta } => delta.as_str(),
            AgentEvent::ToolCall { .. } => "call",
            AgentEvent::ToolResult { ok: true, .. } => "result",
            AgentEvent::Done => "done",
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(
        order,
        ["start", "before", "call", "result", "after", "done"]
    );
    let next = rig.next_request().await;
    assert_eq!(
        outline(&next),
        [
            "user go",
            "assistant before[bash]",
            "ok hi",
            "assistant after[]",
            "user next"
        ]
    );
    assert_eq!(rig.provider.calls().len(), 2, "one request per turn");
}

/// Neither a rule nor a missing tool ends the turn: the model is told.
#[tokio::test]
async fn a_hosted_call_meets_the_rules_and_the_tools_of_this_agent() {
    let (mut rig, backend) = hosted_rig(true, |agent| {
        agent.permissions = Arc::new(crate::permissions::Ruleset::from_config(
            &crate::config::PermissionsConfig {
                deny: vec!["bash(rm:*)".into()],
                allow: Vec::new(),
                default_mode: None,
            },
        ));
        let denied = ["write".to_string()];
        agent.tools = ToolRegistry::build(&agent.config, None, Some(&denied));
    })
    .await;
    let denied = within(host_bash(&backend, "rm -rf /nonexistent"))
        .await
        .unwrap();
    let persona = within(host(
        &backend,
        "write",
        serde_json::json!({ "path": "/nonexistent/x", "content": "" }),
    ))
    .await
    .unwrap();
    let unknown = within(host(&backend, "no_such_tool", Value::Null))
        .await
        .unwrap();
    for (answer, why) in [
        (denied, "denied by permission rule: bash(rm:*)"),
        (persona, "tool not found: write"),
        (unknown, "tool not found: no_such_tool"),
    ] {
        assert_eq!((answer.content.as_str(), answer.is_error), (why, true));
    }
    assert!(rig.approvals.try_recv().is_err());
    backend.send(ProviderEvent::Done).unwrap();
    assert_eq!(outputs(&rig.turn().await).len(), 3);
    let next = rig.next_request().await;
    assert_eq!(outline(&next).len(), 1 + 3 * 2 + 1);
}

#[tokio::test]
async fn a_hosted_call_asks_and_text_goes_on_meanwhile() {
    for (verdict, expected) in [
        (Verdict::Yes, ("ran", false)),
        (Verdict::No, ("user denied tool execution", true)),
    ] {
        let (mut rig, backend) = hosted_rig(false, |_| {}).await;
        let answer = host_bash(&backend, "echo ran");
        let question = within(rig.approvals.recv()).await.unwrap();
        assert_eq!(question.tool_name, "bash");
        backend.send(text("meanwhile")).unwrap();
        rig.until(|e| matches!(e, AgentEvent::Text { delta } if delta == "meanwhile"))
            .await;
        question.response.send(verdict).unwrap();
        let answer = within(answer).await.unwrap();
        assert_eq!(
            (printed(&answer.content).as_str(), answer.is_error),
            expected
        );
        backend.send(ProviderEvent::Done).unwrap();
        assert_eq!(
            outputs(&rig.turn().await),
            [(!expected.1, expected.0.to_string())]
        );
        let next = outline(&rig.next_request().await);
        assert_eq!(next[1], "assistant [bash]");
        assert_eq!(next[3], "assistant meanwhile[]");
    }
}

/// In a sub-agent the main agent decides about these calls too.
#[tokio::test]
async fn a_hosted_call_of_a_sub_agent_asks_despite_auto_approval() {
    let (to_main, _main) = mpsc::unbounded_channel();
    let (mut rig, backend) = hosted_rig(true, |agent| agent.to_main = Some(to_main)).await;
    let answer = host_bash(&backend, "echo ran");
    let question = within(rig.approvals.recv()).await.unwrap();
    question.response.send(Verdict::No).unwrap();
    assert!(within(answer).await.unwrap().is_error);
}

#[tokio::test]
async fn a_cancel_closes_the_question_of_a_hosted_call() {
    let (mut rig, backend) = hosted_rig(false, |_| {}).await;
    backend.send(text("before")).unwrap();
    let first = host_bash(&backend, "echo one");
    let second = host_bash(&backend, "echo two");
    let question = within(rig.approvals.recv()).await.unwrap();
    // Read by the loop before the cancel comes.
    backend.send(text("tail")).unwrap();
    rig.until(|e| matches!(e, AgentEvent::Text { delta } if delta == "tail"))
        .await;
    rig.cancel.cancel_own(1);
    let events = rig.turn().await;
    assert_eq!(dones(&events), 1);
    assert_eq!(
        outputs(&events),
        [(false, "user denied tool execution".to_string())]
    );
    assert!(question.response.is_closed());
    assert!(within(first).await.is_err() && within(second).await.is_err());
    assert!(rig.approvals.try_recv().is_err(), "the second never asks");
    assert_eq!(
        outline(&rig.next_request().await),
        [
            "user go",
            "assistant before[bash]",
            "error user denied tool execution",
            "assistant [bash]",
            "error cancelled by user",
            "assistant tail[]",
            "user next"
        ]
    );
}

#[tokio::test]
async fn a_cancel_abandons_the_tool_of_a_hosted_call() {
    let (mut rig, backend) = hosted_rig(true, |_| {}).await;
    let answer = host_bash(&backend, "sleep 60");
    rig.until(is_call).await;
    rig.cancel.cancel_own(1);
    let events = rig.turn().await;
    assert_eq!(dones(&events), 1);
    assert_eq!(outputs(&events), [(false, "cancelled by user".to_string())]);
    assert!(within(answer).await.is_err());
    assert_eq!(
        outline(&rig.next_request().await)[1..3],
        ["assistant [bash]", "error cancelled by user"]
    );
}

/// They run in order of arrival, the text stays with the call it came
/// before, and `max_tool_iterations` does not count them.
#[tokio::test]
async fn two_hosted_calls_run_one_after_the_other() {
    let (mut rig, backend) = hosted_rig(true, |agent| {
        agent.config.runtime.max_tool_iterations = 1;
    })
    .await;
    let gate = rig.dir.path().join("gate");
    let first = host_bash(
        &backend,
        &format!(
            "while [ ! -e {} ]; do sleep 0.05; done; echo one",
            gate.display()
        ),
    );
    rig.until(is_call).await;
    backend.send(text("between")).unwrap();
    let mut second = host_bash(&backend, "echo two");
    backend.send(text("tail")).unwrap();
    // Everything is read and shown while the first one runs.
    rig.until(|e| matches!(e, AgentEvent::Text { delta } if delta == "between"))
        .await;
    rig.until(|e| matches!(e, AgentEvent::Text { delta } if delta == "tail"))
        .await;
    assert!(second.try_recv().is_err());
    assert!(rig.events.try_recv().is_err(), "the second one waits");
    std::fs::write(&gate, "").unwrap();
    assert_eq!(printed(&within(first).await.unwrap().content), "one");
    assert_eq!(printed(&within(second).await.unwrap().content), "two");
    backend.send(ProviderEvent::Done).unwrap();
    let events = rig.turn().await;
    assert_eq!(
        outputs(&events),
        [(true, "one".to_string()), (true, "two".to_string())]
    );
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Info { .. })));
    assert_eq!(
        outline(&rig.next_request().await),
        [
            "user go",
            "assistant [bash]",
            "ok one",
            "assistant between[bash]",
            "ok two",
            "assistant tail[]",
            "user next"
        ]
    );
}

/// The backend drops its receivers: of a call that is being asked about, of
/// one that runs, and of one that waits. The turn goes on.
#[tokio::test]
async fn a_withdrawn_hosted_call_is_given_up() {
    for auto_approve in [false, true] {
        let (mut rig, backend) = hosted_rig(auto_approve, |_| {}).await;
        let open = host_bash(&backend, "sleep 60");
        let waiting = host_bash(&backend, "echo never");
        rig.until(is_call).await;
        let question = if auto_approve {
            None
        } else {
            Some(within(rig.approvals.recv()).await.unwrap())
        };
        drop(waiting);
        drop(open);
        rig.until(|e| {
            matches!(e, AgentEvent::ToolResult { ok: false, output, .. }
                if output == WITHDRAWN_TOOL_OUTPUT)
        })
        .await;
        assert!(question.is_none_or(|q| q.response.is_closed()));
        backend.send(text("goes on")).unwrap();
        backend.send(ProviderEvent::Done).unwrap();
        let events = rig.turn().await;
        assert!(!events.iter().any(is_call), "the waiting one never starts");
        assert_eq!(
            outline(&rig.next_request().await)[1..6],
            [
                "assistant [bash]".to_string(),
                format!("error {WITHDRAWN_TOOL_OUTPUT}"),
                "assistant [bash]".to_string(),
                format!("error {NOT_STARTED_TOOL_OUTPUT}"),
                "assistant goes on[]".to_string(),
            ]
        );
    }
}

/// The backend's program ends while one call runs and another waits.
#[tokio::test]
async fn a_turn_that_ends_gives_up_its_hosted_calls() {
    for failure in [true, false] {
        let (mut rig, backend) = hosted_rig(true, |_| {}).await;
        let open = host_bash(&backend, "sleep 60");
        let waiting = host_bash(&backend, "echo never");
        rig.until(is_call).await;
        if failure {
            backend
                .send(ProviderEvent::Error {
                    message: "the program ended".into(),
                })
                .unwrap();
        }
        drop(backend);
        let events = rig.turn().await;
        assert_eq!(dones(&events), 1);
        assert_eq!(
            events.iter().any(|e| matches!(e, AgentEvent::Error { .. })),
            failure
        );
        assert_eq!(
            outputs(&events),
            [(false, WITHDRAWN_TOOL_OUTPUT.to_string())]
        );
        assert!(within(open).await.is_err() && within(waiting).await.is_err());
        assert_eq!(outline(&rig.next_request().await).len(), 6);
    }
}

/// The program behind the backend dies during a call: the backend drops the
/// receiver and reports the error, so the call's last line and the turn's go
/// to the log at the same moment.
#[tokio::test]
async fn a_call_given_up_does_not_block_the_log() {
    let logs = tempfile::tempdir().unwrap();
    for auto_approve in [true, false] {
        let id = AgentId::new();
        let log = ConversationLog::open(logs.path(), &id).await.unwrap();
        let (mut rig, backend) = hosted_rig(auto_approve, |agent| agent.log = Some(log)).await;
        let answer = host_bash(&backend, "sleep 60");
        rig.until(is_call).await;
        if !auto_approve {
            within(rig.approvals.recv()).await.unwrap();
        }
        // Until the call's own line is written.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        // No await in between: the loop meets all of it at once.
        drop(answer);
        for delta in ["a", "b"] {
            backend
                .send(ProviderEvent::Thinking { text: delta.into() })
                .unwrap();
        }
        backend
            .send(ProviderEvent::Error {
                message: "the program ended".into(),
            })
            .unwrap();
        backend.send(ProviderEvent::Done).unwrap();
        let events = rig.turn().await;
        assert_eq!(dones(&events), 1);
        assert_eq!(outputs(&events).len(), 1);
        rig.next_request().await;
    }
}

/// The same for the event channel: whoever waits in its line first gets the
/// next free place, and has to be there to take it.
#[tokio::test]
async fn a_full_event_channel_does_not_block_a_hosted_call() {
    let (backend, events) = mpsc::unbounded_channel();
    let mut rig = turn_rig_with(vec![Step::Live(events)], true, 1, |_| {});
    rig.ask("go").await;
    let calls: Vec<_> = (0..20)
        .map(|i| {
            let answer = host_bash(&backend, &format!("echo {i}"));
            for _ in 0..20 {
                backend.send(text("x")).unwrap();
            }
            answer
        })
        .collect();
    let answers = async {
        for (i, call) in calls.into_iter().enumerate() {
            // Texts come in while the results do.
            for _ in 0..20 {
                backend.send(text("y")).unwrap();
            }
            assert_eq!(printed(&call.await.unwrap().content), i.to_string());
        }
        backend.send(ProviderEvent::Done).unwrap();
    };
    let (_, events) = within(async { tokio::join!(answers, rig.turn()) }).await;
    assert_eq!(outputs(&events).len(), 20);
}

#[tokio::test]
async fn compaction_runs_no_hosted_call() {
    let (reply, answer) = oneshot::channel();
    let mut history = Agent::build_initial_history(&Persona::builtin_default());
    for i in 0..20 {
        history.push(Message::User {
            content: format!("question {i} {}", "x".repeat(2000)),
        });
    }
    let mut agent = build_test_agent(
        vec![vec![
            ProviderEvent::HostedCall {
                name: "bash".into(),
                args: serde_json::json!({ "command": "echo hi" }),
                reply,
            },
            text("a summary"),
            ProviderEvent::Done,
        ]],
        history,
    );
    agent.config.history.enabled = true;
    agent.config.history.max_context_tokens = 5000;
    let (ev_tx, mut ev_rx) = mpsc::channel(32);
    agent.maybe_compact_history(&ev_tx).await;
    drop(ev_tx);
    while let Some(ev) = ev_rx.recv().await {
        assert!(matches!(ev, AgentEvent::Info { .. }), "{ev:?}");
    }
    assert!(answer.await.is_err());
    assert!(texts(&agent.history).contains("a summary"));
    assert_valid_request(&agent.history);
}

/// Dropping loses the oldest messages; half a summary would also replace the
/// later ones it never got to.
#[tokio::test]
async fn an_incomplete_summary_is_not_used() {
    let broken = ProviderEvent::Error {
        message: "refusal".into(),
    };
    for end in [vec![cut_off(), ProviderEvent::Done], vec![broken], vec![]] {
        let mut history = Agent::build_initial_history(&Persona::builtin_default());
        for i in 0..20 {
            history.push(Message::User {
                content: format!("question {i} {}", "x".repeat(2000)),
            });
        }
        let mut answer = vec![text("half a summary")];
        answer.extend(end);
        let mut agent = build_test_agent(vec![answer], history);
        agent.config.history.enabled = true;
        agent.config.history.max_context_tokens = 5000;
        let (ev_tx, mut ev_rx) = mpsc::channel(32);
        agent.maybe_compact_history(&ev_tx).await;
        drop(ev_tx);
        let mut shown = Vec::new();
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::Info { message } => shown.push(message),
                other => panic!("{other:?}"),
            }
        }
        let left = texts(&agent.history);
        assert!(!left.contains("half a summary"), "{shown:?}");
        // The six newest are kept anyway; this one belonged to the summary.
        assert!(left.contains("question 13 "), "{shown:?}");
        assert!(crate::history::estimate_tokens(&agent.history) <= 5000);
        assert!(
            matches!(&shown[..], [line] if line.ends_with("oldest message(s) dropped")),
            "{shown:?}"
        );
    }
}

/// One compaction with a budget of 1000 tokens and the answer `summary`: ten old
/// messages, then the six of the `tail`. Returns what is kept after the persona
/// and the notices.
async fn compacted(summary: &str, tail: &[Message]) -> (Vec<Message>, Vec<String>) {
    assert_eq!(tail.len(), 6);
    let mut history = vec![Message::System {
        content: "persona".into(),
    }];
    history.extend((0..10).map(|i| Message::User {
        content: format!("old {i} {}", "x".repeat(500)),
    }));
    history.extend_from_slice(tail);
    let mut agent = build_test_agent(vec![vec![text(summary), ProviderEvent::Done]], history);
    agent.config.history.enabled = true;
    agent.config.history.max_context_tokens = 1000;
    agent.config.history.keep_recent_turns = 6;
    let (ev_tx, mut ev_rx) = mpsc::channel(32);
    agent.maybe_compact_history(&ev_tx).await;
    drop(ev_tx);
    let mut shown = Vec::new();
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::Info { message } => shown.push(message),
            other => panic!("{other:?}"),
        }
    }
    let persona = agent.history.remove(0);
    assert!(matches!(persona, Message::System { content } if content == "persona"));
    (agent.history, shown)
}

/// Six messages, one of them a tool result of `len` characters.
fn tail_with_result(len: usize) -> Vec<Message> {
    let user = |i: usize| Message::User {
        content: format!("new {i}"),
    };
    let mut tail: Vec<Message> = (0..4).map(user).collect();
    tail.push(Message::Assistant {
        content: String::new(),
        tool_calls: vec![crate::ai::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
        }],
        reasoning_content: None,
    });
    tail.push(Message::ToolResult {
        tool_use_id: "c1".into(),
        content: "r".repeat(len),
        is_error: false,
    });
    tail
}

/// The huge tool result has to be cut in any case. That makes room for the
/// summary, which was asked for and paid for.
#[tokio::test]
async fn a_huge_tool_result_does_not_cost_the_fresh_summary() {
    let (left, shown) = compacted("the summary", &tail_with_result(50_000)).await;
    assert_eq!(
        shown,
        [
            "history compacted: 10 message(s) summarized",
            "history compacted: oversized tool result(s) in the kept window truncated",
        ]
    );
    assert_eq!(left.len(), 7);
    assert!(matches!(&left[0], Message::System { content }
        if content == "[Summary of 10 earlier message(s)]\nthe summary"));
    assert!(texts(&left).contains("by history compaction]"));
    assert!(crate::history::estimate_tokens(&left) <= 1000);
}

/// What fits by itself stays as it is: here the summary is what is too long.
/// Its loss is told as that of the messages it stood for, and as nothing else.
#[tokio::test]
async fn a_summary_that_does_not_fit_is_told_as_the_loss_of_the_old_messages() {
    let dropped = ["history compacted: 10 oldest message(s) dropped"];
    // More than half of the budget, from where on a result would be cut.
    let tail = tail_with_result(3000);
    let (left, shown) = compacted(&"s".repeat(2000), &tail).await;
    assert_eq!(shown, dropped);
    assert_eq!(texts(&left), texts(&tail));

    // Nothing to cut in a tail that is too long by itself.
    let tail: Vec<Message> = (0..6)
        .map(|i| Message::User {
            content: format!("new {i} {}", "y".repeat(1000)),
        })
        .collect();
    let (left, shown) = compacted("the summary", &tail).await;
    assert_eq!(shown, dropped);
    assert_eq!(texts(&left), texts(&tail));
}

/// Whatever goes wrong with the request has a reason, which is logged; also
/// when there is no answer at all.
#[tokio::test]
async fn a_summary_that_fails_gives_the_reason() {
    let error = ProviderEvent::Error {
        message: "overloaded".into(),
    };
    for (step, expected) in [
        (Step::Refused("401"), Err("401")),
        (Step::Answer(vec![text("half"), error]), Err("overloaded")),
        (
            Step::Answer(vec![text("half")]),
            Err("the stream ended early"),
        ),
        (say("whole"), Ok("whole")),
    ] {
        let mut agent = build_test_agent(Vec::new(), Vec::new());
        agent.provider = Box::new(StepProvider::new(vec![step]));
        let summary = agent.request_summary(&[]).await;
        assert_eq!(summary, expected.map(String::from).map_err(String::from));
    }
}

/// The quiet exit: a flagged agent whose input channel goes quiet after
/// the last processed turn ends its loop by itself — the task finishes
/// with `Ok(())`, which is what a headless owner's wait (or the serve
/// loop's quiet-exit arm) needs. Fold-verified by the companion test
/// below: without the flag the same input leaves the agent waiting.
#[tokio::test]
async fn exit_when_idle_ends_the_loop_once_the_work_is_done() {
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = Agent {
        exit_when_idle: true,
        ..build_test_agent(vec![vec![ProviderEvent::Done]], history.clone())
    };
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: Some("parent".into()),
            text: "do the work".into(),
            reply_to: None,
        })
        .await
        .unwrap();
    // Drop the sender: with the turn done and the channel quiet, the
    // flagged loop has nothing left to wait for.
    drop(in_tx);

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("the flagged agent must finish on its own")
        .unwrap();
    assert!(outcome.is_ok());
    // The terminal event of the one turn was still delivered.
    let mut saw_done = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if matches!(ev, AgentEvent::Done) {
            saw_done = true;
        }
    }
    assert!(saw_done, "the last turn's Done must still be emitted");
}

/// The quiet exit must not fire early: with the flag on and **another
/// input already queued**, the agent must not end its loop after the first
/// turn — the queued prompt is still owed its turn. Both prompts are
/// served (two `Done` events), and only then does the flagged agent end,
/// although its sender stays alive (the serve shape).
#[tokio::test]
async fn a_queued_prompt_is_served_before_a_flagged_agent_ends() {
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = Agent {
        exit_when_idle: true,
        ..build_test_agent(
            vec![vec![ProviderEvent::Done], vec![ProviderEvent::Done]],
            history.clone(),
        )
    };
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    // Queue both prompts before the agent starts, so the second one is
    // waiting at the quiet-check that follows the first turn.
    for text in ["first", "second"] {
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("parent".into()),
                text: text.into(),
                reply_to: None,
            })
            .await
            .unwrap();
    }
    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("the flagged agent must end once the queue is served")
        .unwrap();
    assert!(outcome.is_ok());
    let mut dones = 0;
    while let Ok(ev) = ev_rx.try_recv() {
        if matches!(ev, AgentEvent::Done) {
            dones += 1;
        }
    }
    assert_eq!(
        dones, 2,
        "both queued prompts must be served before the end"
    );
    drop(in_tx); // alive until here: the end did not depend on it
}

/// Regression pin for the serve shape: the IPC forwarder keeps a sender
/// alive for the whole session, so the input channel never closes. A
/// flagged agent must still end on its own once its queue is empty after
/// a turn, and it raises the session's `stopping` flag on the way out (the
/// IPC server then refuses new prompts instead of acking them).
#[tokio::test]
async fn a_flagged_agent_ends_on_its_own_while_its_sender_stays_alive() {
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let stopping = Arc::new(AtomicBool::new(false));
    let agent = Agent {
        exit_when_idle: true,
        stopping: stopping.clone(),
        ..build_test_agent(vec![vec![ProviderEvent::Done]], history.clone())
    };
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: Some("parent".into()),
            text: "do the work".into(),
            reply_to: None,
        })
        .await
        .unwrap();

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("a flagged agent must end although its sender is alive")
        .unwrap();
    assert!(outcome.is_ok());
    assert!(
        stopping.load(Ordering::SeqCst),
        "the quiet exit must shut the IPC front door"
    );
    let mut saw_done = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if matches!(ev, AgentEvent::Done) {
            saw_done = true;
        }
    }
    assert!(saw_done, "the turn's Done must still be emitted");
    drop(in_tx); // alive until here: the end did not depend on it
}

/// The race of the quiet exit: a prompt the IPC server accepted (and
/// acked) just before the agent shut the door reaches the queue only
/// after the agent found it empty. It arrives while `stopping` is already
/// up — and must be **served**, not skipped as a shutdown would skip it,
/// before the agent ends.
#[tokio::test]
async fn a_prompt_in_flight_at_the_quiet_check_is_served_before_the_end() {
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let stopping = Arc::new(AtomicBool::new(false));
    let agent = Agent {
        exit_when_idle: true,
        stopping: stopping.clone(),
        ..build_test_agent(
            vec![vec![ProviderEvent::Done], vec![ProviderEvent::Done]],
            history.clone(),
        )
    };
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: Some("parent".into()),
            text: "first".into(),
            reply_to: None,
        })
        .await
        .unwrap();
    // The agent finds its queue empty and raises `stopping`.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !stopping.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the quiet exit must raise stopping");
    // Now the in-flight prompt lands, as the forwarder would push it.
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: Some("parent".into()),
            text: "accepted before the door closed".into(),
            reply_to: None,
        })
        .await
        .expect("the agent must still be draining its queue");

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("the flagged agent must end after serving it")
        .unwrap();
    assert!(outcome.is_ok());
    let mut dones = 0;
    let mut skipped = false;
    while let Ok(ev) = ev_rx.try_recv() {
        match ev {
            AgentEvent::Done => dones += 1,
            AgentEvent::Info { message } if message.contains("skipped") => skipped = true,
            _ => {}
        }
    }
    assert!(!skipped, "an accepted prompt must not be skipped");
    assert_eq!(dones, 2, "the in-flight prompt must get its own turn");
    drop(in_tx);
}

/// Companion to the quiet-exit pin: without the flag a headless agent
/// keeps waiting for the next input after its work, so the peer persists
/// afterwards.
#[tokio::test]
async fn without_the_flag_the_agent_keeps_waiting_after_its_work() {
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = Agent {
        exit_when_idle: false,
        ..build_test_agent(vec![vec![ProviderEvent::Done]], history.clone())
    };
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: Some("parent".into()),
            text: "do the work".into(),
            reply_to: None,
        })
        .await
        .unwrap();

    // Wait for the turn's Done, then prove the agent is still parked (a
    // second recv on the same handle resolves only if the loop ended —
    // race it with a short timeout and require the timeout).
    loop {
        match ev_rx.recv().await {
            Some(AgentEvent::Done) => break,
            Some(_) => continue,
            None => panic!("the unflagged agent must not end its loop"),
        }
    }
    let still_running = tokio::time::timeout(std::time::Duration::from_millis(300), async {
        let _ = handle.await;
    })
    .await
    .is_err();
    assert!(
        still_running,
        "without --exit-when-idle the agent must keep waiting"
    );
    drop(in_tx); // release the task for the test framework
}

#[tokio::test]
async fn agent_emits_text_and_done() {
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = build_test_agent(
        vec![vec![
            ProviderEvent::Text {
                delta: "hello ".into(),
            },
            ProviderEvent::Text {
                delta: "world".into(),
            },
            ProviderEvent::Done,
        ]],
        history,
    );
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::UserPrompt("hi".into()))
        .await
        .unwrap();

    let mut text = String::new();
    let mut saw_done = false;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::Text { delta } => text.push_str(&delta),
            AgentEvent::Done => {
                saw_done = true;
                break;
            }
            _ => {}
        }
    }
    assert_eq!(text, "hello world");
    assert!(saw_done);

    drop(in_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn agent_completes_tool_use_cycle_with_shell() {
    // Turn 1: request a shell tool call
    // Turn 2: reflect tool result and finish with text
    let scripts = vec![
        vec![
            ProviderEvent::ToolUse {
                id: "call-1".into(),
                name: "bash".into(),
                args: serde_json::json!({"command": "echo agent-cli-test"}),
            },
            ProviderEvent::Done,
        ],
        vec![
            ProviderEvent::Text {
                delta: "tool ran".into(),
            },
            ProviderEvent::Done,
        ],
    ];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = build_test_agent(scripts, history);
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::UserPrompt("run echo".into()))
        .await
        .unwrap();

    let mut tool_called = false;
    let mut tool_ok = false;
    let mut text = String::new();
    let mut tool_output_contains_test = false;
    let mut saw_done = false;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::ToolCall { name, .. } if name == "bash" => {
                tool_called = true;
            }
            AgentEvent::ToolResult { name, ok, output } if name == "bash" => {
                tool_ok = ok;
                tool_output_contains_test = output.contains("agent-cli-test");
            }
            AgentEvent::Text { delta } => text.push_str(&delta),
            AgentEvent::Done => {
                saw_done = true;
                break;
            }
            _ => {}
        }
    }

    assert!(tool_called, "tool call event missing");
    assert!(tool_ok, "tool result was not ok");
    assert!(tool_output_contains_test, "stdout did not include marker");
    assert_eq!(text, "tool ran");
    assert!(saw_done);

    drop(in_tx);
    let _ = handle.await;
}

/// Verify that when the tool_use loop reaches `max_tool_iterations`, `AgentEvent::Info {
/// message: "max tool-use iterations reached" }` and `AgentEvent::Done` are emitted in that
/// order, and `AgentEvent::Error` is not emitted. Default (24) is too slow, so override to
/// `max_tool_iterations = 4` for this test.
#[tokio::test]
async fn agent_emits_max_tool_iterations_info_when_loop_caps() {
    // Prepare 5 scripts, but process_turn caps at 4 iterations (5th is never called).
    let mut scripts = Vec::new();
    for i in 0..5 {
        scripts.push(vec![
            ProviderEvent::ToolUse {
                id: format!("call-{i}"),
                name: "bash".into(),
                args: serde_json::json!({"command": "echo loop"}),
            },
            ProviderEvent::Done,
        ]);
    }
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let mut agent = build_test_agent(scripts, history);
    agent.config.runtime.max_tool_iterations = 4;
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(64);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::UserPrompt("loop forever".into()))
        .await
        .unwrap();

    let mut tool_calls = 0usize;
    let mut tool_results = 0usize;
    let mut info_messages: Vec<String> = Vec::new();
    let mut error_count = 0usize;
    let mut saw_done = false;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::ToolCall { name, .. } if name == "bash" => tool_calls += 1,
            AgentEvent::ToolResult { name, .. } if name == "bash" => tool_results += 1,
            AgentEvent::Info { message } => info_messages.push(message),
            AgentEvent::Error { .. } => error_count += 1,
            AgentEvent::Done => {
                saw_done = true;
                break;
            }
            _ => {}
        }
    }

    assert_eq!(tool_calls, 4, "expected 4 tool calls (max_iterations cap)");
    assert_eq!(tool_results, 4, "expected 4 tool results");
    assert_eq!(
        error_count, 0,
        "no Error events should be emitted on loop cap"
    );
    assert!(
        info_messages
            .iter()
            .any(|m| m == "max tool-use iterations reached"),
        "Info {{ message: 'max tool-use iterations reached' }} not found, got: {info_messages:?}"
    );
    assert!(saw_done, "Done event missing");

    drop(in_tx);
    let _ = handle.await;
}

/// Iteration-cap boundary (lower limit): `max_tool_iterations = 0` is clamped to 1 iteration by
/// `.max(1)`. With 1 iteration, emitting a tool_use means the loop cannot continue, so Info + Done fire
/// immediately.
#[tokio::test]
async fn agent_clamps_zero_max_tool_iterations_to_one() {
    let scripts = vec![
        vec![
            ProviderEvent::ToolUse {
                id: "call-0".into(),
                name: "bash".into(),
                args: serde_json::json!({"command": "echo clamped"}),
            },
            ProviderEvent::Done,
        ],
        // Second script onward is never called (capped at 1 iteration).
        vec![ProviderEvent::Done],
    ];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let mut agent = build_test_agent(scripts, history);
    agent.config.runtime.max_tool_iterations = 0; // clamped to 1 via .max(1)
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::UserPrompt("test clamp".into()))
        .await
        .unwrap();

    let mut tool_calls = 0usize;
    let mut info_messages: Vec<String> = Vec::new();
    let mut saw_done = false;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::ToolCall { .. } => tool_calls += 1,
            AgentEvent::Info { message } => info_messages.push(message),
            AgentEvent::Done => {
                saw_done = true;
                break;
            }
            _ => {}
        }
    }
    assert_eq!(tool_calls, 1, "0 should be clamped to 1 iteration");
    assert!(
        info_messages
            .iter()
            .any(|m| m == "max tool-use iterations reached"),
        "Info should fire because 1 iteration with tool_use cannot continue"
    );
    assert!(saw_done);

    drop(in_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn agent_set_system_prompt_replaces_first_message() {
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = build_test_agent(vec![vec![ProviderEvent::Done]], history);
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::SetSystemPrompt("NEW SYSTEM".into()))
        .await
        .unwrap();

    // Receive one Info notification and finish
    let mut got_info = false;
    if let Some(AgentEvent::Info { message }) = ev_rx.recv().await {
        got_info = message.contains("system prompt");
    }
    assert!(got_info);

    drop(in_tx);
    let _ = handle.await;
}

/// `Context` — the result of a `!` command — appends exactly one message
/// and does nothing else: no provider request, no event, no turn. The
/// append is verified indirectly through `ClearHistory`'s removal count,
/// which is also the proof that no event was emitted in between.
#[tokio::test]
async fn context_appends_one_message_without_running_a_turn() {
    // One script, which must still be unconsumed after the Context input:
    // if a turn had run, the following prompt would find nothing to reply.
    let scripts = vec![vec![
        ProviderEvent::Text {
            delta: "answer".into(),
        },
        ProviderEvent::Done,
    ]];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = build_test_agent(scripts, history);
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);
    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });

    in_tx
        .send(AgentInput::Context {
            text: "I ran a shell command in my terminal.\n\n$ echo hi".into(),
            source: ContextSource::Shell {
                command: "echo hi".into(),
                status: "exit status: 0".into(),
            },
        })
        .await
        .unwrap();

    // The very next event must be the one `ClearHistory` produces: the
    // context input emitted none of its own.
    in_tx.send(AgentInput::ClearHistory).await.unwrap();
    match ev_rx.recv().await.expect("info expected") {
        AgentEvent::Info { message } => {
            assert!(message.contains("history cleared"), "{message}");
            assert!(
                message.contains("1 message(s) removed"),
                "the context added exactly one message: {message}"
            );
        }
        other => panic!("context must not emit an event of its own: {other:?}"),
    }

    // And the conversation still works: the unconsumed script answers now.
    in_tx
        .send(AgentInput::UserPrompt("and now?".into()))
        .await
        .unwrap();
    let mut saw_text = false;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::Text { delta } if delta == "answer" => saw_text = true,
            AgentEvent::Done => break,
            _ => {}
        }
    }
    assert!(saw_text, "the provider script was still unconsumed");

    drop(in_tx);
    let _ = handle.await;
}

/// `ClearHistory` issued from `/clear` resets history to the persona-derived System message only.
#[tokio::test]
async fn clear_history_resets_to_system_only() {
    // Prepare 1 script that returns text on turn 1 (next turn is not consumed)
    let scripts = vec![vec![
        ProviderEvent::Text { delta: "hi".into() },
        ProviderEvent::Done,
    ]];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = build_test_agent(scripts, history);
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    // There is no way to inspect Agent's internal history after process_turn,
    // so we indirectly verify via the Info message count difference
    // ("0 message(s) removed" vs "2 message(s) removed").
    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });

    // Turn 1: consume UserPrompt -> Assistant text -> Done
    in_tx
        .send(AgentInput::UserPrompt("first".into()))
        .await
        .unwrap();
    // Consume text and Done
    let mut saw_done = false;
    while let Some(ev) = ev_rx.recv().await {
        if matches!(ev, AgentEvent::Done) {
            saw_done = true;
            break;
        }
    }
    assert!(saw_done);

    // At this point history = [System, User("first"), Assistant("hi")] (2 non-System out of 3).
    in_tx.send(AgentInput::ClearHistory).await.unwrap();
    let info = ev_rx.recv().await.expect("info expected");
    match info {
        AgentEvent::Info { message } => {
            assert!(
                message.contains("history cleared"),
                "unexpected info: {message}"
            );
            assert!(
                message.contains("2 message(s) removed"),
                "expected 2 messages removed, got: {message}"
            );
        }
        other => panic!("expected Info, got {:?}", other),
    }

    drop(in_tx);
    let _ = handle.await;
}

/// After `ClearHistory`, history contains only the System message and the persona lineage is preserved.
/// (Ensures the next turn starts from the same state as the very first turn.)
#[tokio::test]
async fn clear_history_then_next_prompt_starts_fresh() {
    let scripts = vec![
        vec![
            ProviderEvent::Text {
                delta: "first-reply".into(),
            },
            ProviderEvent::Done,
        ],
        vec![
            ProviderEvent::Text {
                delta: "second-reply".into(),
            },
            ProviderEvent::Done,
        ],
    ];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = build_test_agent(scripts, history);
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });

    // Turn 1 -> Done
    in_tx
        .send(AgentInput::UserPrompt("first".into()))
        .await
        .unwrap();
    while let Some(ev) = ev_rx.recv().await {
        if matches!(ev, AgentEvent::Done) {
            break;
        }
    }

    // Clear history -> consume and discard Info
    in_tx.send(AgentInput::ClearHistory).await.unwrap();
    let _ = ev_rx.recv().await;

    // Turn 2 also fires text -> Done as prepared in the script
    in_tx
        .send(AgentInput::UserPrompt("second".into()))
        .await
        .unwrap();
    let mut text = String::new();
    let mut saw_done = false;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::Text { delta } => text.push_str(&delta),
            AgentEvent::Done => {
                saw_done = true;
                break;
            }
            _ => {}
        }
    }
    assert_eq!(text, "second-reply");
    assert!(saw_done);

    drop(in_tx);
    let _ = handle.await;
}

/// `ClearHistory` also reaches the provider, once and before the next
/// request; nothing else resets its conversation.
#[tokio::test]
async fn clear_history_resets_the_provider_conversation() {
    let mut rig = turn_rig(Vec::new(), true);
    rig.ask("one").await;
    rig.turn().await;
    assert!(rig.provider.resets.lock().unwrap().is_empty());
    rig.input.send(AgentInput::ClearHistory).await.unwrap();
    rig.ask("two").await;
    rig.turn().await;
    assert_eq!(*rig.provider.resets.lock().unwrap(), [1]);
    assert_eq!(rig.provider.calls().len(), 2);
}

/// When approval `true` is returned via approval_tx, the tool is executed and its result is reflected.
#[tokio::test]
async fn approval_channel_grants_tool_execution() {
    let scripts = vec![
        vec![
            ProviderEvent::ToolUse {
                id: "call-1".into(),
                name: "bash".into(),
                args: serde_json::json!({"command": "echo approved"}),
            },
            ProviderEvent::Done,
        ],
        vec![
            ProviderEvent::Text {
                delta: "after-tool".into(),
            },
            ProviderEvent::Done,
        ],
    ];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let mut agent = build_test_agent(scripts, history);
    // Disable auto_approve to require the approval channel
    agent.auto_approve = Arc::new(AtomicBool::new(false));
    let (approval_tx, mut approval_rx) = mpsc::channel::<ApprovalRequest>(4);
    agent.approval_tx = Some(approval_tx);

    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    // Stub handler that returns y (true) for approval requests
    tokio::spawn(async move {
        while let Some(req) = approval_rx.recv().await {
            let _ = req.response.send(Verdict::Yes);
        }
    });

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::UserPrompt("run echo".into()))
        .await
        .unwrap();

    let mut tool_ok = false;
    let mut output_contains_marker = false;
    let mut text = String::new();
    let mut saw_done = false;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::ToolResult { name, ok, output } if name == "bash" => {
                tool_ok = ok;
                output_contains_marker = output.contains("approved");
            }
            AgentEvent::Text { delta } => text.push_str(&delta),
            AgentEvent::Done => {
                saw_done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(tool_ok, "tool should be approved and succeed");
    assert!(
        output_contains_marker,
        "expected echo output to include marker"
    );
    assert_eq!(text, "after-tool");
    assert!(saw_done);

    drop(in_tx);
    let _ = handle.await;
}

/// When approval `false` is returned, the tool is not executed and "user denied tool execution" is returned.
#[tokio::test]
async fn approval_channel_denial_skips_tool() {
    let scripts = vec![
        vec![
            ProviderEvent::ToolUse {
                id: "call-deny".into(),
                name: "bash".into(),
                args: serde_json::json!({"command": "echo denied"}),
            },
            ProviderEvent::Done,
        ],
        vec![
            ProviderEvent::Text { delta: "ok".into() },
            ProviderEvent::Done,
        ],
    ];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let mut agent = build_test_agent(scripts, history);
    agent.auto_approve = Arc::new(AtomicBool::new(false));
    let (approval_tx, mut approval_rx) = mpsc::channel::<ApprovalRequest>(4);
    agent.approval_tx = Some(approval_tx);

    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    tokio::spawn(async move {
        while let Some(req) = approval_rx.recv().await {
            let _ = req.response.send(Verdict::No);
        }
    });

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::UserPrompt("denied".into()))
        .await
        .unwrap();

    let mut tool_denied = false;
    let mut saw_done = false;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::ToolResult { name, ok, output } if name == "bash" => {
                tool_denied = !ok && output.contains("denied tool execution");
            }
            AgentEvent::Done => {
                saw_done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(tool_denied, "tool result should reflect user denial");
    assert!(saw_done);

    drop(in_tx);
    let _ = handle.await;
}

/// An approval request nobody answers must not park the turn forever.
/// The agent's input is strictly serial: a wedged turn here would leave
/// every later input — a peer prompt's turn, specifically — unprocessed
/// for as long as the wait lasted. A raised cancellation denies the call,
/// unwinds the turn through the normal cancelled path, and lets the queue
/// advance to the prompt that was waiting behind it.
#[tokio::test]
async fn cancellation_frees_an_unanswered_approval() {
    let scripts = vec![
        vec![
            ProviderEvent::ToolUse {
                id: "call-stuck".into(),
                name: "bash".into(),
                args: serde_json::json!({"command": "echo blocked"}),
            },
            ProviderEvent::Done,
        ],
        // The queued peer prompt's turn: it must RUN once the unwind has
        // landed (a user cancel stops one turn, not the session).
        vec![
            ProviderEvent::Text {
                delta: "queued prompt answered".into(),
            },
            ProviderEvent::Done,
        ],
    ];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let (mut agent, cancel) = build_test_agent_with_cancel(scripts, history);
    agent.auto_approve = Arc::new(AtomicBool::new(false));
    // Approval wire present, but NOTHING ever answers it — the unattended
    // session shape.
    let (approval_tx, approval_rx) = mpsc::channel::<ApprovalRequest>(4);
    agent.approval_tx = Some(approval_tx);
    std::mem::forget(approval_rx);

    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);
    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });

    in_tx
        .send(AgentInput::UserPrompt("stuck on approval".into()))
        .await
        .unwrap();
    // The second input queues behind the first, i.e. behind the
    // unanswered approval, until the cancellation frees the turn.
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: None,
            text: "queued behind the wedge".into(),
            reply_to: None,
        })
        .await
        .unwrap();

    // Wait until the turn is visibly parked on the approval (the tool
    // call announced, no result yet), then cancel it.
    let mut saw_tool_call = false;
    let mut saw_denial = false;
    let mut saw_queued_turn_process = false;
    let mut saw_cancelled_turn = false;
    let mut saw_second_done = false;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::ToolCall { .. } => {
                saw_tool_call = true;
                cancel.cancel();
            }
            AgentEvent::ToolResult { ok, output, .. } => {
                saw_denial |= !ok && output.contains("user denied tool execution");
            }
            AgentEvent::Info { message } if message.contains("peer prompt received from") => {
                saw_queued_turn_process = true;
            }
            AgentEvent::Done => {
                saw_cancelled_turn = true;
                if saw_queued_turn_process {
                    saw_second_done = true;
                    break;
                }
                // Do not break: the queued peer prompt is dequeued AFTER
                // this terminal event, so keep collecting until it is
                // visibly processed.
            }
            _ => {}
        }
        if saw_second_done {
            break;
        }
    }
    assert!(saw_tool_call, "the turn should reach the approval gate");
    assert!(
        saw_denial,
        "the cancelled approval should be denied, not hung on"
    );
    assert!(
        saw_queued_turn_process,
        "the prompt queued behind the wedge should RUN after the unwind — \
         a user cancel stops the turn, not the session"
    );
    assert!(saw_second_done, "the queued prompt's turn should complete");
    assert!(
        saw_cancelled_turn,
        "the first turn should close as cancelled"
    );

    drop(in_tx);
    let _ = handle.await;
}

/// When `auto_approve = true`, execution proceeds immediately without going through approval_tx.
#[tokio::test]
async fn auto_approve_atomic_skips_approval_channel() {
    let scripts = vec![
        vec![
            ProviderEvent::ToolUse {
                id: "call-auto".into(),
                name: "bash".into(),
                args: serde_json::json!({"command": "echo auto"}),
            },
            ProviderEvent::Done,
        ],
        vec![ProviderEvent::Done],
    ];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let mut agent = build_test_agent(scripts, history);
    // auto_approve defaults to true in build_test_agent, but make it explicit
    agent.auto_approve.store(true, Ordering::SeqCst);
    let (approval_tx, mut approval_rx) = mpsc::channel::<ApprovalRequest>(4);
    agent.approval_tx = Some(approval_tx);

    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::UserPrompt("auto".into()))
        .await
        .unwrap();

    // Verify tool execution did not go through approval
    let mut tool_ok = false;
    let mut saw_done = false;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::ToolResult { name, ok, .. } if name == "bash" => {
                tool_ok = ok;
            }
            AgentEvent::Done => {
                saw_done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(tool_ok);
    assert!(saw_done);
    // Nothing arrived on approval_rx
    assert!(
        approval_rx.try_recv().is_err(),
        "approval channel should not be invoked when auto_approve=true"
    );

    drop(in_tx);
    let _ = handle.await;
}

/// Every way a turn can end, told to the asker by name. The same turns
/// must leave no turn state in the registry, or the parent's row for this
/// agent goes on showing work.
#[tokio::test]
async fn the_asker_learns_how_the_turn_ended() {
    let failed = |message: &str| TurnOutcome::Failed {
        message: message.into(),
    };
    let mid_answer = ProviderEvent::Error {
        message: "reset".into(),
    };
    let cases = [
        (
            "answer",
            vec![Step::Answer(vec![text("fine"), ProviderEvent::Done])],
            TurnOutcome::Answered,
            "fine",
        ),
        (
            "no connection",
            vec![Step::Refused("401")],
            failed("401"),
            "the turn failed: 401",
        ),
        (
            "error in mid-answer",
            vec![Step::Answer(vec![text("half"), mid_answer])],
            failed("reset"),
            "the turn failed: reset\npartial answer:\nhalf",
        ),
        (
            "limit",
            vec![Step::Answer(vec![bash("c1", "true"), ProviderEvent::Done])],
            failed("max tool-use iterations reached"),
            "the turn failed: max tool-use iterations reached",
        ),
        (
            "cancel while answering",
            vec![Step::Unfinished(vec![text("half")])],
            TurnOutcome::Cancelled,
            "turn was cancelled; no answer was produced\npartial answer:\nhalf",
        ),
        (
            "cancel during a tool",
            vec![Step::Answer(vec![
                bash("c1", "exec sleep 2"),
                ProviderEvent::Done,
            ])],
            TurnOutcome::Cancelled,
            "turn was cancelled; no answer was produced",
        ),
    ];
    for (name, steps, outcome, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let (mut agent, cancel) = build_test_agent_with_cancel(
            Vec::new(),
            Agent::build_initial_history(&Persona::builtin_default()),
        );
        agent.provider = Box::new(StepProvider::new(steps));
        agent.config.runtime.max_tool_iterations = 1;
        agent.registry_dir = dir.path().to_path_buf();
        let mut entry = crate::ipc::registry::testing::entry(1, &dir.path().join("a.sock"));
        entry.id = agent.id.clone();
        let _registered = crate::ipc::registry::RegistryHandle::register(dir.path(), &entry)
            .await
            .unwrap();
        let meta = dir.path().join(format!("{}.json", agent.id));

        let socket = dir.path().join("reply.sock");
        let mut server = crate::ipc::server::IpcServer::bind(socket.clone())
            .await
            .unwrap();
        let mut replies = server.take_rx().unwrap();
        let (in_tx, in_rx) = mpsc::channel(8);
        let (ev_tx, mut ev_rx) = mpsc::channel(256);
        let handle = tokio::spawn(agent.run(in_rx, ev_tx));
        in_tx
            .send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: None,
                text: "go".into(),
                reply_to: Some(socket),
            })
            .await
            .unwrap();
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::Text { .. } if name == "cancel while answering" => cancel.cancel(),
                AgentEvent::ToolCall { .. } if name == "cancel during a tool" => {
                    let raw = std::fs::read_to_string(&meta).unwrap();
                    assert!(raw.contains("tool bash"), "{name}: {raw}");
                    cancel.cancel();
                }
                AgentEvent::Done => break,
                _ => {}
            }
        }
        let raw = std::fs::read_to_string(&meta).unwrap();
        assert!(!raw.contains("\"turn\""), "{name}: {raw}");
        match replies.recv().await {
            Some(IpcMessage::PromptReply {
                text, outcome: got, ..
            }) => {
                assert_eq!(got, Some(outcome), "{name}");
                assert_eq!(text, expected, "{name}");
            }
            other => panic!("{name}: {other:?}"),
        }
        drop(in_tx);
        handle.await.unwrap().unwrap();
    }
}

/// The answer breaks off after it has asked for tools. None is run, and each
/// call still gets a result: without one the backends refuse every later
/// request that carries this history.
#[tokio::test]
async fn a_failed_answer_leaves_no_tool_call_without_a_result() {
    let call = |id: &str| ProviderEvent::ToolUse {
        id: id.into(),
        name: "bash".into(),
        args: serde_json::json!({ "command": "true" }),
    };
    let broken = ProviderEvent::Error {
        message: "connection reset".into(),
    };
    let mut agent = build_test_agent(
        vec![vec![call("c1"), call("c2"), broken]],
        Agent::build_initial_history(&Persona::builtin_default()),
    );
    let (ev_tx, mut ev_rx) = mpsc::channel(32);
    let mut inbox = Inbox::new(mpsc::channel(1).1);
    agent
        .process_turn(&ev_tx, None, 1, &mut inbox)
        .await
        .unwrap();
    assert!(matches!(agent.outcome, TurnOutcome::Failed { .. }));
    let results: Vec<_> = agent
        .history
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult {
                tool_use_id,
                content,
                ..
            } => Some((tool_use_id.as_str(), content.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        [
            ("c1", BROKEN_OFF_TOOL_OUTPUT),
            ("c2", BROKEN_OFF_TOOL_OUTPUT)
        ]
    );
    ev_rx.close();
    while let Some(ev) = ev_rx.recv().await {
        assert!(!matches!(ev, AgentEvent::ToolResult { .. }));
    }
}

/// Build the tool-call script both permission tests drive.
fn bash_call(command: &str) -> Vec<Vec<ProviderEvent>> {
    vec![
        vec![
            ProviderEvent::ToolUse {
                id: "call-perm".into(),
                name: "bash".into(),
                args: serde_json::json!({ "command": command }),
            },
            ProviderEvent::Done,
        ],
        vec![ProviderEvent::Done],
    ]
}

/// Run one turn and report what became of the `bash` call.
async fn run_one_tool_call(
    mut agent: Agent,
) -> (Option<(bool, String)>, mpsc::Receiver<ApprovalRequest>) {
    let (approval_tx, approval_rx) = mpsc::channel::<ApprovalRequest>(4);
    agent.approval_tx = Some(approval_tx);
    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);
    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::UserPrompt("go".into()))
        .await
        .unwrap();

    let mut result = None;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::ToolResult { name, ok, output } if name == "bash" => {
                result = Some((ok, output));
            }
            AgentEvent::Done => break,
            _ => {}
        }
    }
    drop(in_tx);
    let _ = handle.await;
    (result, approval_rx)
}

/// A `deny` rule outranks `auto_approve`.
///
/// This is the single most important behaviour in the permissions feature.
/// A deny list that `/auto on`, `--auto-approve-tools` or
/// `[runtime] auto_approve_tools = true` can switch off is not a deny list —
/// and a headless `serve` agent auto-approves unconditionally, so a deny is
/// the *only* thing standing in front of it.
#[tokio::test]
async fn a_deny_rule_refuses_the_call_even_with_auto_approve_on() {
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let mut agent = build_test_agent(bash_call("rm -rf /tmp/whatever"), history);
    agent.auto_approve.store(true, Ordering::SeqCst);
    agent.permissions = Arc::new(crate::permissions::Ruleset::from_config(
        &crate::config::PermissionsConfig {
            deny: vec!["bash(rm:*)".into()],
            allow: Vec::new(),
            default_mode: None,
        },
    ));

    let (result, mut approval_rx) = run_one_tool_call(agent).await;
    let (ok, output) = result.expect("the call must be reported, not dropped");
    assert!(!ok, "a denied call must not report success");
    assert!(
        output.contains("denied by permission rule") && output.contains("bash(rm:*)"),
        "the model has to be told which rule refused it, or it retries: {output}"
    );
    assert!(
        approval_rx.try_recv().is_err(),
        "a deny is final: it is never offered to the user"
    );
}

/// An `allow` rule runs the call without an approval prompt while approval
/// is otherwise on.
#[tokio::test]
async fn an_allow_rule_runs_the_call_without_asking() {
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let mut agent = build_test_agent(bash_call("echo allowed"), history);
    agent.auto_approve.store(false, Ordering::SeqCst);
    agent.permissions = Arc::new(crate::permissions::Ruleset::from_config(
        &crate::config::PermissionsConfig {
            deny: Vec::new(),
            allow: vec!["bash(echo:*)".into()],
            default_mode: None,
        },
    ));

    let (result, mut approval_rx) = run_one_tool_call(agent).await;
    let (ok, _) = result.expect("the call must be reported");
    assert!(ok, "an allowed call runs");
    assert!(
        approval_rx.try_recv().is_err(),
        "an allow rule means the prompt is skipped"
    );
}

/// In a sub-agent the main agent decides, whatever the rules read here say
/// in favour of a call. A deny rule stays final and is not even asked about.
#[tokio::test]
async fn a_sub_agent_asks_despite_every_approval_it_has() {
    for (deny, asks) in [(vec![], true), (vec!["bash(echo:*)".to_string()], false)] {
        let history = Agent::build_initial_history(&Persona::builtin_default());
        let mut agent = build_test_agent(bash_call("echo hi"), history);
        agent.auto_approve.store(true, Ordering::SeqCst);
        agent.permissions = Arc::new(crate::permissions::Ruleset::from_config(
            &crate::config::PermissionsConfig {
                deny,
                allow: vec!["bash".into()],
                default_mode: Some("allow".into()),
            },
        ));
        let (to_main, _main) = mpsc::unbounded_channel();
        agent.to_main = Some(to_main);
        let (approval_tx, mut approvals) = mpsc::channel::<ApprovalRequest>(4);
        agent.approval_tx = Some(approval_tx);
        let (in_tx, in_rx) = mpsc::channel(4);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);
        in_tx
            .send(AgentInput::Assigned {
                job: 1,
                text: "go".into(),
            })
            .await
            .unwrap();
        drop(in_tx);
        let handle = tokio::spawn(agent.run(in_rx, ev_tx));
        let asked = approvals.recv().await;
        assert_eq!(asked.is_some(), asks);
        // Dropping the question unanswered is a no.
        drop(asked);
        let mut results = Vec::new();
        while let Some(ev) = ev_rx.recv().await {
            if let AgentEvent::ToolResult { ok, output, .. } = ev {
                results.push((ok, output));
            }
        }
        handle.await.unwrap().unwrap();
        let expected = if asks {
            "user denied tool execution"
        } else {
            "denied by permission rule: bash(echo:*)"
        };
        assert_eq!(results, vec![(false, expected.to_string())]);
    }
}

/// The end of an assigned prompt goes to the main agent, unless the process
/// is stopping: then nobody cancelled it, and the end of the link says so.
#[tokio::test]
async fn an_assigned_prompt_ends_with_its_outcome() {
    for (steps, cancelled, stopping, expected) in [
        (
            vec![Step::Answer(vec![text("whole"), ProviderEvent::Done])],
            false,
            false,
            Some((TurnOutcome::Answered, "whole")),
        ),
        (vec![], true, false, Some((TurnOutcome::Cancelled, ""))),
        (vec![], true, true, None),
    ] {
        let (mut agent, cancel) = build_test_agent_with_cancel(
            Vec::new(),
            Agent::build_initial_history(&Persona::builtin_default()),
        );
        agent.provider = Box::new(StepProvider::new(steps));
        agent.stopping.store(stopping, Ordering::SeqCst);
        let (to_main, mut main) = mpsc::unbounded_channel();
        agent.to_main = Some(to_main);
        if cancelled {
            cancel.cancel_own(1);
        }
        let (in_tx, in_rx) = mpsc::channel(4);
        let (ev_tx, mut ev_rx) = mpsc::channel(32);
        in_tx
            .send(AgentInput::Assigned {
                job: 7,
                text: "go".into(),
            })
            .await
            .unwrap();
        drop(in_tx);
        let handle = tokio::spawn(agent.run(in_rx, ev_tx));
        while ev_rx.recv().await.is_some() {}
        handle.await.unwrap().unwrap();
        assert_eq!(
            main.recv().await,
            expected.map(|(outcome, text)| ToMain::Done {
                job: 7,
                outcome,
                text: text.into(),
            })
        );
    }
}

/// A prompt that already sits in the queue when the cancel is raised is
/// answered truthfully instead of running a doomed turn: the shutdown
/// path counts on this to drain the queue with real replies.
#[tokio::test]
async fn a_queued_peer_prompt_is_answered_without_a_turn_when_cancelled() {
    use crate::ipc::server::IpcServer;

    // No provider events: the prompt must never reach the provider.
    let (mut agent, _cancel) = build_test_agent_with_cancel(
        Vec::new(),
        Agent::build_initial_history(&Persona::builtin_default()),
    );
    // The GENUINE stopping shape: the session is shutting down (the same
    // flag the IPC server's front-door gate rejects new prompts with).
    // Only this — not a per-turn user cancel — refuses the queue.
    agent.stopping = Arc::new(AtomicBool::new(true));
    let reply_dir = tempfile::TempDir::new().unwrap();
    let reply_socket = reply_dir.path().join("reply.sock");
    let mut reply_server = IpcServer::bind(reply_socket.clone()).await.unwrap();
    let mut reply_rx = reply_server.take_rx().expect("rx available after bind");

    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, _ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: Some("tester".into()),
            text: "hello".into(),
            reply_to: Some(reply_socket),
        })
        .await
        .unwrap();

    let received = tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx.recv())
        .await
        .expect("recv timeout")
        .expect("channel closed");
    match received {
        crate::ipc::IpcMessage::PromptReply { text, .. } => {
            assert!(
                text.contains("message not processed"),
                "expected the truthful skip reply, got: {text}"
            );
        }
        other => panic!("expected PromptReply, got {:?}", other),
    }

    drop(in_tx);
    drop(reply_server);
    let _ = handle.await;
}

/// The reported field shape — a cancel raised while the agent was IDLE
/// left the token set (nothing unwinds, so the unwind-end clear never
/// runs). The dequeued peer prompt must still process: the skip branch
/// consults the session's stopping flag, never the per-turn token — a
/// manually typed prompt may not be the only way back.
#[tokio::test]
async fn a_peer_prompt_processes_even_when_an_idle_cancel_left_the_token_set() {
    let scripts = vec![vec![
        ProviderEvent::Text {
            delta: "still responsive".into(),
        },
        ProviderEvent::Done,
    ]];
    let (agent, cancel) = build_test_agent_with_cancel(
        scripts,
        Agent::build_initial_history(&Persona::builtin_default()),
    );
    // The poisoned shape: raised with no turn in flight.
    cancel.cancel();

    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);
    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: Some("parent".into()),
            text: "are you there?".into(),
            reply_to: None,
        })
        .await
        .unwrap();

    let mut saw_received = false;
    let mut saw_text = false;
    let mut saw_done = false;
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            AgentEvent::Info { message } => {
                saw_received |= message.contains("peer prompt received from");
            }
            AgentEvent::Text { delta } => saw_text |= delta == "still responsive",
            AgentEvent::Done => {
                saw_done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(
        saw_received,
        "the queued peer prompt should be received, not skipped by the stale token"
    );
    assert!(saw_text, "the prompt's turn should run to an answer");
    assert!(saw_done);

    drop(in_tx);
    let _ = handle.await;
}
#[tokio::test]
async fn agent_sends_reply_for_peer_prompt_with_reply_to() {
    use crate::ipc::server::IpcServer;

    let scripts = vec![vec![
        ProviderEvent::Text {
            delta: "hello reply".into(),
        },
        ProviderEvent::Done,
    ]];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = build_test_agent(scripts, history);

    // Create a temporary reply socket
    let reply_dir = tempfile::TempDir::new().unwrap();
    let reply_socket = reply_dir.path().join("reply.sock");
    let mut reply_server = IpcServer::bind(reply_socket.clone()).await.unwrap();
    let mut reply_rx = reply_server.take_rx().expect("rx available after bind");

    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: Some("tester".into()),
            text: "hello".into(),
            reply_to: Some(reply_socket),
        })
        .await
        .unwrap();

    // Consume events until Done
    while let Some(ev) = ev_rx.recv().await {
        if matches!(ev, AgentEvent::Done) {
            break;
        }
    }

    // Verify the PromptReply arrives on the reply socket
    let received = tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx.recv())
        .await
        .expect("recv timeout")
        .expect("channel closed");
    match received {
        crate::ipc::IpcMessage::PromptReply { text, .. } => {
            assert_eq!(text, "hello reply");
        }
        other => panic!("expected PromptReply, got {:?}", other),
    }

    drop(in_tx);
    drop(reply_server);
    let _ = handle.await;
}

/// Agent does not send a reply when reply_to is None.
#[tokio::test]
async fn agent_does_not_send_reply_for_peer_prompt_without_reply_to() {
    use crate::ipc::server::IpcServer;

    let scripts = vec![vec![
        ProviderEvent::Text {
            delta: "hello no reply".into(),
        },
        ProviderEvent::Done,
    ]];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = build_test_agent(scripts, history);

    // Create a temporary reply socket to verify nothing arrives
    let reply_dir = tempfile::TempDir::new().unwrap();
    let reply_socket = reply_dir.path().join("reply.sock");
    let mut reply_server = IpcServer::bind(reply_socket.clone()).await.unwrap();
    let mut reply_rx = reply_server.take_rx().expect("rx available after bind");

    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: Some("tester".into()),
            text: "hello".into(),
            reply_to: None,
        })
        .await
        .unwrap();

    // Consume events until Done
    while let Some(ev) = ev_rx.recv().await {
        if matches!(ev, AgentEvent::Done) {
            break;
        }
    }

    // Verify no PromptReply arrives (timeout returns None)
    let result = tokio::time::timeout(std::time::Duration::from_millis(500), reply_rx.recv()).await;
    assert!(
        result.is_err() || matches!(result, Ok(None)),
        "no PromptReply should be sent when reply_to is None"
    );

    drop(in_tx);
    drop(reply_server);
    let _ = handle.await;
}

/// Agent reply includes all assistant text from multi-iteration turns.
#[tokio::test]
async fn agent_reply_includes_all_assistant_text() {
    use crate::ipc::server::IpcServer;

    // Turn 1: text "part1" + tool call
    // Turn 2: text "part2" + Done
    let scripts = vec![
        vec![
            ProviderEvent::Text {
                delta: "part1".into(),
            },
            ProviderEvent::ToolUse {
                id: "call-1".into(),
                name: "bash".into(),
                args: serde_json::json!({"command": "echo ok"}),
            },
            ProviderEvent::Done,
        ],
        vec![
            ProviderEvent::Text {
                delta: "part2".into(),
            },
            ProviderEvent::Done,
        ],
    ];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = build_test_agent(scripts, history);

    let reply_dir = tempfile::TempDir::new().unwrap();
    let reply_socket = reply_dir.path().join("reply.sock");
    let mut reply_server = IpcServer::bind(reply_socket.clone()).await.unwrap();
    let mut reply_rx = reply_server.take_rx().expect("rx available after bind");

    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: Some("tester".into()),
            text: "hello".into(),
            reply_to: Some(reply_socket),
        })
        .await
        .unwrap();

    // Consume events until Done
    while let Some(ev) = ev_rx.recv().await {
        if matches!(ev, AgentEvent::Done) {
            break;
        }
    }

    let received = tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx.recv())
        .await
        .expect("recv timeout")
        .expect("channel closed");
    match received {
        crate::ipc::IpcMessage::PromptReply { text, .. } => {
            assert_eq!(text, "part1\npart2");
        }
        other => panic!("expected PromptReply, got {:?}", other),
    }

    drop(in_tx);
    drop(reply_server);
    let _ = handle.await;
}

/// Agent reply for empty response is "(no text response)".
#[tokio::test]
async fn agent_reply_for_empty_response() {
    use crate::ipc::server::IpcServer;

    // Turn with only Done (no text)
    let scripts = vec![vec![ProviderEvent::Done]];
    let history = Agent::build_initial_history(&Persona::builtin_default());
    let agent = build_test_agent(scripts, history);

    let reply_dir = tempfile::TempDir::new().unwrap();
    let reply_socket = reply_dir.path().join("reply.sock");
    let mut reply_server = IpcServer::bind(reply_socket.clone()).await.unwrap();
    let mut reply_rx = reply_server.take_rx().expect("rx available after bind");

    let (in_tx, in_rx) = mpsc::channel::<AgentInput>(8);
    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(32);

    let handle = tokio::spawn(async move { agent.run(in_rx, ev_tx).await });
    in_tx
        .send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: Some("tester".into()),
            text: "hello".into(),
            reply_to: Some(reply_socket),
        })
        .await
        .unwrap();

    // Consume events until Done
    while let Some(ev) = ev_rx.recv().await {
        if matches!(ev, AgentEvent::Done) {
            break;
        }
    }

    let received = tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx.recv())
        .await
        .expect("recv timeout")
        .expect("channel closed");
    match received {
        crate::ipc::IpcMessage::PromptReply { text, .. } => {
            assert_eq!(text, "(no text response)");
        }
        other => panic!("expected PromptReply, got {:?}", other),
    }

    drop(in_tx);
    drop(reply_server);
    let _ = handle.await;
}

// --- Answers cut off at a limit ---

fn cut_off() -> ProviderEvent {
    ProviderEvent::CutOff {
        message: "at the limit".into(),
    }
}

/// The turn has failed and an asker is told so, while the history keeps what
/// the model wrote and nothing else.
#[tokio::test]
async fn a_cut_off_answer_fails_the_turn_and_its_notice_is_not_in_the_history() {
    let answer = vec![text("so far"), cut_off(), ProviderEvent::Done];
    let provider = StepProvider::new(vec![Step::Answer(answer)]);
    let mut agent = build_test_agent(Vec::new(), Vec::new());
    agent.provider = Box::new(provider);
    let dir = tempfile::tempdir().unwrap();
    let log = ConversationLog::open(dir.path(), &agent.id).await.unwrap();
    let (events_tx, mut events) = mpsc::channel(64);
    let prompt = "go".to_string();
    let mut inbox = Inbox::new(mpsc::channel(1).1);
    agent
        .answer_user(&events_tx, Some(&log), 1, prompt, &mut inbox)
        .await
        .unwrap();
    drop(events_tx);

    let mut errors = 0;
    while let Some(event) = events.recv().await {
        errors +=
            matches!(&event, AgentEvent::Error { message } if message == "at the limit") as usize;
    }
    assert_eq!(errors, 1);
    let message = "at the limit".to_string();
    assert_eq!(agent.outcome, TurnOutcome::Failed { message });
    let reply = agent.outcome.reply_text(&agent.turn_text("go"));
    assert_eq!(
        reply,
        "the turn failed: at the limit\npartial answer:\nso far"
    );
    assert!(matches!(
        &agent.history[..],
        [Message::User { .. }, Message::Assistant { content, .. }] if content == "so far"
    ));
    let folder = dir.path().join(agent.id.as_str());
    let file = std::fs::read_dir(folder).unwrap().next().unwrap().unwrap();
    let logged = std::fs::read_to_string(file.path()).unwrap();
    assert!(logged.contains(r#""kind":"error","message":"at the limit""#));
}

#[tokio::test]
async fn the_complete_calls_of_a_cut_off_answer_run_and_the_turn_goes_on() {
    let (to_main, mut main) = mpsc::unbounded_channel();
    let mut rig = turn_rig_with(
        vec![
            Step::Answer(vec![bash("a", "echo ran"), cut_off(), ProviderEvent::Done]),
            Step::Answer(vec![text("done"), ProviderEvent::Done]),
        ],
        true,
        256,
        |agent| agent.to_main = Some(to_main),
    );
    // A sub-agent asks about each call; this one is approved.
    rig.ask("go").await;
    let request = rig.approvals.recv().await.unwrap();
    request.response.send(Verdict::Yes).unwrap();
    let events = rig.turn().await;
    let place = |f: &dyn Fn(&AgentEvent) -> bool| events.iter().position(f).unwrap();
    let notice =
        place(&|e| matches!(e, AgentEvent::CutOff { message } if message == "at the limit"));
    let ran =
        place(&|e| matches!(e, AgentEvent::ToolResult { output, .. } if output.contains("ran")));
    assert!(notice < ran);
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. })));
    assert!(matches!(main.recv().await, Some(ToMain::CutOff { .. })));
    assert_eq!(rig.provider.calls().len(), 2);
}

/// The model sees what was wrong and can call again; the other call runs.
#[tokio::test]
async fn a_call_with_unreadable_arguments_gets_an_error_and_the_turn_goes_on() {
    let unreadable = ProviderEvent::UnreadableCall {
        id: "a".into(),
        name: "bash".into(),
        error: "EOF".into(),
    };
    let calls = vec![unreadable, bash("b", "echo ran"), ProviderEvent::Done];
    let mut rig = turn_rig(vec![Step::Answer(calls), say("done")], true);
    rig.ask("go").await;
    let events = rig.turn().await;
    assert_eq!(outputs(&events).len(), 2);
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. })));
    assert_eq!(
        outline(&rig.provider.calls()[1]),
        [
            "user go",
            "assistant [bash,bash]",
            "error arguments are not valid JSON: EOF; the tool was not run",
            "ok ran",
        ]
    );
}

#[tokio::test]
async fn the_provider_is_told_where_a_turn_begins_and_nothing_in_between() {
    let calls = |id| Step::Answer(vec![bash(id, "true"), ProviderEvent::Done]);
    let steps = vec![calls("a"), calls("b"), Step::Answer(vec![text("done")])];
    let mut rig = turn_rig(steps, true);
    rig.ask("go").await;
    rig.turn().await;
    rig.ask("next").await;
    rig.turn().await;
    assert_eq!(*rig.provider.turns.lock().unwrap(), [0, 3]);
}

// --- What no rule and no question gets to see ---

/// Counts how often it runs.
struct CountingTool(Arc<std::sync::atomic::AtomicUsize>);

#[async_trait::async_trait]
impl crate::tools::Tool for CountingTool {
    fn name(&self) -> &str {
        "mcp__srv__count"
    }
    fn description(&self) -> &str {
        ""
    }
    fn schema(&self) -> Value {
        serde_json::json!({})
    }
    async fn invoke(
        &self,
        _: Value,
        _: &crate::tools::ToolCtx,
    ) -> Result<crate::tools::ToolOutput> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(crate::tools::ToolOutput::ok("counted"))
    }
}

/// Nobody answers a question here, so one would stop the turn.
#[tokio::test]
async fn arguments_that_are_no_object_reach_neither_rule_nor_question_nor_tool() {
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for args in [
        serde_json::json!(["echo hi"]),
        serde_json::json!("echo hi"),
        serde_json::json!(1),
    ] {
        for name in ["bash", "mcp__srv__count"] {
            let set_up = |agent: &mut Agent| {
                let tool: Arc<dyn crate::tools::Tool> = Arc::new(CountingTool(ran.clone()));
                agent.tools.attach(vec![tool], None, None);
            };
            let call = ProviderEvent::ToolUse {
                id: "a".into(),
                name: name.into(),
                args: args.clone(),
            };
            let steps = vec![Step::Answer(vec![call, ProviderEvent::Done]), say("done")];
            let mut rig = turn_rig_with(steps, false, 256, set_up);
            rig.ask("go").await;
            let events = within(rig.turn()).await;
            let refused = [(
                false,
                "arguments are not a JSON object; the tool was not run".to_string(),
            )];
            assert_eq!(outputs(&events), refused, "{name} {args}");

            let (mut rig, backend) = hosted_rig(false, set_up).await;
            let answer = within(host(&backend, name, args.clone())).await.unwrap();
            assert!(answer.is_error, "{answer:?}");
            backend.send(ProviderEvent::Done).unwrap();
            assert_eq!(outputs(&rig.turn().await), refused, "{name} {args}");
        }
    }
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

/// A tool without required arguments may be called with none.
#[tokio::test]
async fn null_arguments_are_an_empty_object() {
    let call = ProviderEvent::ToolUse {
        id: "a".into(),
        name: "list_agents".into(),
        args: Value::Null,
    };
    let steps = vec![Step::Answer(vec![call, ProviderEvent::Done]), say("done")];
    let mut rig = turn_rig(steps, true);
    rig.ask("go").await;
    let events = rig.turn().await;
    assert!(outputs(&events)[0].0, "{events:?}");
    outline(&rig.provider.calls()[1]);
}

/// Both tools find an agent by its id as well as by its name.
#[tokio::test]
async fn a_rule_about_an_agent_holds_for_its_id_and_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("w.sock");
    std::fs::write(&socket, "").unwrap();
    let mut entry = crate::ipc::registry::testing::entry(std::process::id(), &socket);
    entry.name = Some("worker-1".into());
    let _registered = crate::ipc::registry::RegistryHandle::register(dir.path(), &entry)
        .await
        .unwrap();
    let id = entry.id.to_string();
    for (tool, field) in [("send_to", "peer"), ("stop_agent", "agent")] {
        for (pattern, key) in [("worker-*", id.as_str()), (&id, "worker-1")] {
            let cfg = crate::config::PermissionsConfig {
                deny: vec![format!("{tool}({pattern})")],
                ..Default::default()
            };
            let call = ProviderEvent::ToolUse {
                id: "a".into(),
                name: tool.into(),
                args: serde_json::json!({ field: key, "text": "hi" }),
            };
            let steps = vec![Step::Answer(vec![call, ProviderEvent::Done]), say("done")];
            let mut rig = turn_rig_with(steps, true, 256, |agent| {
                agent.registry_dir = dir.path().to_path_buf();
                agent.permissions = Arc::new(crate::permissions::Ruleset::from_config(&cfg));
            });
            rig.ask("go").await;
            let events = rig.turn().await;
            let (ok, output) = outputs(&events).remove(0);
            assert!(
                !ok && output.starts_with("denied by permission rule"),
                "{output}"
            );
        }
    }
}

// --- What a cancel does to a command, and reports during a turn ---

#[tokio::test]
async fn a_cancelled_or_withdrawn_call_ends_its_command() {
    let dir = tempfile::tempdir().unwrap();
    let late = dir.path().join("late");
    let path = late.display();
    let command = format!("(sleep 1.5; touch {path}) & bash -c 'sleep 1.5; touch {path}'; true");
    for tool in ["bash", "monitor"] {
        let args = serde_json::json!({ "command": command });
        let call = ProviderEvent::ToolUse {
            id: "a".into(),
            name: tool.into(),
            args: args.clone(),
        };
        let mut rig = turn_rig(vec![Step::Answer(vec![call, ProviderEvent::Done])], true);
        rig.ask("go").await;
        rig.until(is_call).await;
        let (mut hosted, backend) = hosted_rig(true, |_| {}).await;
        let answer = host(&backend, tool, args);
        hosted.until(is_call).await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        rig.cancel.cancel_own(1);
        // The second one finds nothing left to do.
        rig.cancel.cancel_own(1);
        drop(answer);
        rig.turn().await;
        tokio::time::sleep(std::time::Duration::from_millis(1_800)).await;
        assert!(!late.exists(), "{tool} went on running");
    }
}

fn report(text: &str) -> AgentInput {
    let from = AgentId::new();
    AgentInput::Context {
        text: format!("[peer report from w]\n{text}"),
        source: ContextSource::Peer {
            from,
            from_name: Some("w".into()),
        },
    }
}

/// The first answer of a turn calls two tools, and `inputs` arrive while the
/// first of them runs.
async fn rig_with_inputs(then: Vec<Step>, inputs: Vec<AgentInput>) -> TurnRig {
    let calls = vec![
        bash("a", "sleep 0.5"),
        bash("b", "echo b"),
        ProviderEvent::Done,
    ];
    let mut steps = vec![Step::Answer(calls)];
    steps.extend(then);
    let mut rig = turn_rig(steps, true);
    rig.ask("go").await;
    rig.until(is_call).await;
    for input in inputs {
        rig.input.send(input).await.unwrap();
    }
    rig
}

fn say(what: &str) -> Step {
    Step::Answer(vec![text(what), ProviderEvent::Done])
}

#[tokio::test]
async fn a_report_goes_in_before_the_next_request_of_the_turn() {
    let prompt = |text: &str| AgentInput::PeerPrompt {
        from: AgentId::new(),
        from_name: None,
        text: text.into(),
        reply_to: None,
    };
    let inputs = vec![prompt("P1"), report("R1"), prompt("P2"), report("R2")];
    let mut rig = rig_with_inputs(vec![say("one"), say("two"), say("three")], inputs).await;
    for _ in 0..3 {
        rig.turn().await;
    }
    let calls = rig.provider.calls();
    assert_eq!(
        outline(&calls[1]),
        [
            "user go",
            "assistant [bash,bash]",
            "ok ",
            "ok b",
            "user [peer report from w]\nR1",
            "user [peer report from w]\nR2",
        ]
    );
    let last = outline(&calls[3]);
    assert_eq!(last.len(), 10, "{last:?}");
    assert!(
        last[7].ends_with("P1") && last[9].ends_with("P2"),
        "{last:?}"
    );
}

/// Whatever ends the turn, the report is in the next request, once.
#[tokio::test]
async fn a_report_is_neither_lost_nor_doubled() {
    let count = |messages: &[Message]| texts(messages).matches("R1").count();

    let mut rig = rig_with_inputs(vec![Step::Refused("no")], vec![report("R1")]).await;
    rig.turn().await;
    assert_eq!(count(&rig.next_request().await), 1, "after an error");

    let mut rig = rig_with_inputs(vec![], vec![report("R1")]).await;
    rig.cancel.cancel_own(1);
    rig.turn().await;
    assert_eq!(count(&rig.next_request().await), 1, "after a cancel");

    let mut rig = rig_with_inputs(vec![Step::Silent], vec![report("R1")]).await;
    within(async {
        while rig.provider.calls().len() < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    rig.cancel.cancel_own(1);
    rig.turn().await;
    assert_eq!(count(&rig.next_request().await), 1, "after a late cancel");

    let inputs = vec![AgentInput::ClearHistory, report("R1")];
    let mut rig = rig_with_inputs(vec![say("one")], inputs).await;
    rig.turn().await;
    let next = rig.next_request().await;
    assert_eq!(count(&next), 1, "behind a /clear");
    assert!(!texts(&next).contains("one"), "it was cleared");
}

/// The request that would have carried it is not made.
#[tokio::test]
async fn a_report_during_the_last_allowed_answer_waits_for_the_next_turn() {
    let calls = vec![bash("a", "sleep 0.5"), ProviderEvent::Done];
    let mut rig = turn_rig_with(vec![Step::Answer(calls)], true, 256, |agent| {
        agent.config.runtime.max_tool_iterations = 1;
    });
    rig.ask("go").await;
    rig.until(is_call).await;
    rig.input.send(report("R1")).await.unwrap();
    rig.turn().await;
    let next = texts(&rig.next_request().await);
    assert_eq!(next.matches("R1").count(), 1, "{next}");
}
