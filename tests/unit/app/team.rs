//! The Team against sub-agents made of channels. Time is paused, so a
//! limit passes as soon as nobody has anything left to do.
use super::*;

/// The test's end of one sub-agent.
struct Fake {
    name: String,
    id: AgentId,
    /// Say how the start went.
    ready: oneshot::Sender<std::result::Result<SubAgent, String>>,
}

struct Live {
    name: String,
    id: AgentId,
    from_main: mpsc::UnboundedReceiver<ToSub>,
    to_main: mpsc::UnboundedSender<ToMain>,
}

impl Fake {
    fn ready(self, pid: u32) -> Live {
        let (to_sub, from_main) = mpsc::unbounded_channel();
        let (to_main, from_sub) = mpsc::unbounded_channel();
        let id = self.id.clone();
        let _ = self.ready.send(Ok(SubAgent {
            id,
            pid,
            model: "m".into(),
            to_sub,
            from_sub,
        }));
        Live {
            name: self.name,
            id: self.id,
            from_main,
            to_main,
        }
    }
}

impl Live {
    async fn run(&mut self) -> (u64, String) {
        match self.from_main.recv().await {
            Some(ToSub::Run { job, text }) => (job, text),
            other => panic!("{}: {other:?}", self.name),
        }
    }

    fn done(&self, job: u64, outcome: TurnOutcome, text: &str) {
        let text = text.to_string();
        let _ = self.to_main.send(ToMain::Done { job, outcome, text });
    }

    /// Take one prompt and answer it.
    async fn answer(&mut self, text: &str) -> String {
        let (job, prompt) = self.run().await;
        self.done(job, TurnOutcome::Answered, text);
        prompt
    }

    fn ask(&self, request: u64, job: u64, command: &str) {
        let _ = self.to_main.send(ToMain::Ask {
            request,
            job,
            tool: "bash".into(),
            args: serde_json::json!({ "command": command }),
        });
    }
}

struct FakeCrew {
    born: mpsc::UnboundedSender<Fake>,
    ended: Arc<Mutex<Vec<u32>>>,
    persona: std::result::Result<String, String>,
}

impl Crew for FakeCrew {
    fn start(&self, name: String) -> BoxFuture<'static, std::result::Result<SubAgent, String>> {
        let (ready, started) = oneshot::channel();
        let id = AgentId::new();
        let _ = self.born.send(Fake { name, id, ready });
        Box::pin(async move { started.await.unwrap_or_else(|_| Err("dropped".into())) })
    }

    fn end(&self, pid: u32, _limit: Duration) -> BoxFuture<'static, bool> {
        self.ended.lock().unwrap().push(pid);
        // Number 13 cannot be killed.
        Box::pin(async move { pid != 13 })
    }

    fn reload_persona(&self) -> BoxFuture<'static, std::result::Result<String, String>> {
        let result = self.persona.clone();
        Box::pin(async move { result })
    }
}

struct Rig {
    input: Option<mpsc::Sender<AgentInput>>,
    notices: mpsc::UnboundedReceiver<Notice>,
    approvals: mpsc::Receiver<ApprovalRequest>,
    born: mpsc::UnboundedReceiver<Fake>,
    ended: Arc<Mutex<Vec<u32>>>,
    view: Arc<TeamView>,
    auto: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Rig {
    fn new(max_children: u32) -> Self {
        Self::with(max_children, |_| {})
    }

    fn with(max_children: u32, change: impl FnOnce(&mut TeamSetup)) -> Self {
        Self::build(max_children, Ok("persona reloaded".into()), change)
    }

    fn build(
        max_children: u32,
        persona: std::result::Result<String, String>,
        change: impl FnOnce(&mut TeamSetup),
    ) -> Self {
        let (born_tx, born) = mpsc::unbounded_channel();
        let (notices_tx, notices) = mpsc::unbounded_channel();
        let (approvals_tx, approvals) = mpsc::channel(8);
        let (input, input_rx) = mpsc::channel(32);
        let ended = Arc::<Mutex<Vec<u32>>>::default();
        let id = AgentId::new();
        let view = Arc::new(TeamView::new(Some("main"), &id, Vec::new()));
        let auto = Arc::<AtomicBool>::default();
        let mut setup = TeamSetup {
            crew: Arc::new(FakeCrew {
                born: born_tx,
                ended: ended.clone(),
                persona,
            }),
            view: view.clone(),
            id,
            max_children,
            max_context_tokens: 24_000,
            permissions: Arc::default(),
            registry_dir: "/nonexistent".into(),
            auto_approve: auto.clone(),
            reuse_after_cancel: true,
            show_tool_calls: true,
            theme: Theme::plain(),
            log: None,
            notices: notices_tx,
            approvals: approvals_tx,
        };
        change(&mut setup);
        Rig {
            input: Some(input),
            notices,
            approvals,
            born,
            ended,
            view,
            auto,
            task: tokio::spawn(Team::new(setup).run(input_rx)),
        }
    }

    async fn send(&self, input: AgentInput) {
        if matches!(
            input,
            AgentInput::UserPrompt(_) | AgentInput::PeerPrompt { .. }
        ) {
            self.view.prompt_sent();
        }
        self.input.as_ref().unwrap().send(input).await.unwrap();
    }

    async fn prompt(&self, text: &str) {
        self.send(AgentInput::UserPrompt(text.into())).await;
    }

    async fn peer(&self, from: &AgentId, text: &str) {
        self.send(AgentInput::PeerPrompt {
            from: from.clone(),
            from_name: None,
            text: text.into(),
            reply_to: None,
        })
        .await;
    }

    async fn sub(&mut self, pid: u32) -> Live {
        self.born.recv().await.expect("a new sub-agent").ready(pid)
    }

    /// Wait until everybody has done what there is to do.
    async fn settle(&self) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    async fn shown(&mut self) -> Vec<String> {
        self.settle().await;
        let mut out = Vec::new();
        while let Ok(notice) = self.notices.try_recv() {
            out.push(match notice {
                Notice::Out(text) | Notice::Err(text) => text,
            });
        }
        out
    }

    /// No sub-agent has been started that the test does not know of.
    fn none_born(&mut self) -> bool {
        self.born.try_recv().is_err()
    }

    fn ended(&self) -> Vec<u32> {
        self.ended.lock().unwrap().clone()
    }

    fn rows(&self) -> Vec<String> {
        self.view.rows(|_| None, 79, '*')
    }
}

fn nothing(live: &mut Live) -> bool {
    live.from_main.try_recv().is_err()
}

#[tokio::test(start_paused = true)]
async fn a_prompt_is_answered_and_its_sub_agent_reused() {
    let mut rig = Rig::new(4);
    rig.prompt("one\nmore").await;
    let mut a = rig.sub(1).await;
    assert_eq!(a.name, "main-1");
    assert_eq!(rig.view.open_prompts(), 1);
    assert_eq!(a.answer("first\u{1b}[2J").await, "one\nmore");
    let shown = rig.shown().await;
    assert_eq!(shown.len(), 1);
    assert!(shown[0].starts_with("[answer] main-1 · 0.0s · one"));
    assert!(shown[0].ends_with("\nfirst[2J"), "no escape: {shown:?}");
    assert_eq!(rig.view.open_prompts(), 0);
    assert!(rig.rows().is_empty(), "an idle one has no row");

    rig.prompt("two").await;
    assert_eq!(a.answer("").await, "two", "it knows the rest itself");
    assert!(rig.shown().await[0].ends_with("(no text)"));
    assert!(rig.none_born());
}

#[tokio::test(start_paused = true)]
async fn prompts_run_side_by_side_up_to_the_limit_and_then_wait() {
    let mut rig = Rig::new(2);
    for text in ["one", "two", "three", "four"] {
        rig.prompt(text).await;
    }
    let (mut a, mut b) = (rig.sub(1).await, rig.sub(2).await);
    assert_eq!(rig.shown().await, ["[queued] three", "[queued] four"]);
    assert!(rig.none_born());
    let rows = rig.rows();
    assert_eq!(rows.len(), 2);
    assert!(rows[1].ends_with(" [2 waiting]"), "{rows:?}");

    assert_eq!(a.run().await.1, "one");
    let (job, text) = b.run().await;
    assert!(text.contains("<prompt n=\"1\" state=\"in progress"));
    assert!(text.ends_with("\n\ntwo"));
    b.done(job, TurnOutcome::Answered, "2");
    // The free one takes the next, without what it did itself.
    let (_, text) = b.run().await;
    assert_eq!(text, "three", "all else was in its first message");
    assert!(nothing(&mut a));
}

#[tokio::test(start_paused = true)]
async fn the_one_that_answered_last_goes_on() {
    let mut rig = Rig::new(4);
    rig.prompt("one").await;
    rig.prompt("two").await;
    let (mut a, mut b) = (rig.sub(1).await, rig.sub(2).await);
    b.answer("2").await;
    rig.settle().await;
    a.answer("1").await;
    rig.settle().await;
    rig.prompt("three").await;
    let (_, text) = a.run().await;
    assert!(text.contains("<answer n=\"2\" by=\"main-2\" result=\"answered\">2<"));
    assert!(!text.contains("n=\"1\""), "{text}");
    assert!(nothing(&mut b) && rig.none_born());
}

#[tokio::test(start_paused = true)]
async fn a_limit_of_nothing_means_one() {
    let mut rig = Rig::new(0);
    rig.prompt("one").await;
    rig.prompt("two").await;
    let mut a = rig.sub(1).await;
    a.answer("1").await;
    assert_eq!(a.run().await.1, "two");
    assert!(rig.none_born());
}

#[tokio::test(start_paused = true)]
async fn clear_keeps_its_place_in_the_order() {
    let mut rig = Rig::new(4);
    rig.prompt("one").await;
    rig.send(AgentInput::ClearHistory).await;
    rig.prompt("two").await;
    let mut a = rig.sub(1).await;
    assert_eq!(rig.shown().await, ["[queued] /clear", "[queued] two"]);
    assert!(rig.none_born(), "nothing overtakes it");
    a.answer("1").await;
    let mut b = rig.sub(2).await;
    assert_eq!(b.run().await.1, "two", "nothing is left of before");
    assert!(a.from_main.recv().await.is_none(), "the old one is let go");
    assert_eq!(rig.ended(), [1]);
    assert!(rig.shown().await[1].contains("conversation cleared (2 entries"));
}

#[tokio::test(start_paused = true)]
async fn a_new_persona_gets_new_sub_agents_that_know_the_conversation() {
    let mut rig = Rig::new(4);
    rig.prompt("one").await;
    let mut a = rig.sub(1).await;
    a.answer("1").await;
    rig.settle().await;
    rig.send(AgentInput::SetSystemPrompt("s".into())).await;
    rig.prompt("two").await;
    let mut b = rig.sub(2).await;
    assert!(b.run().await.1.contains(">1</answer>"));
    assert_eq!(rig.ended(), [1]);
    assert_eq!(rig.shown().await[1], "[info] persona reloaded");
}

#[tokio::test(start_paused = true)]
async fn a_persona_that_cannot_be_read_changes_nothing() {
    let mut rig = Rig::build(4, Err("no such file".into()), |_| {});
    rig.prompt("one").await;
    let mut a = rig.sub(1).await;
    a.answer("1").await;
    rig.settle().await;
    rig.send(AgentInput::SetSystemPrompt("s".into())).await;
    assert_eq!(rig.shown().await[1], "[error] no such file");
    rig.prompt("two").await;
    assert_eq!(a.run().await.1, "two");
}

#[tokio::test(start_paused = true)]
async fn a_failed_start_is_reported_and_the_next_prompt_goes_on() {
    let mut rig = Rig::new(1);
    rig.prompt("one").await;
    rig.prompt("two").await;
    let fake = rig.born.recv().await.unwrap();
    let _ = fake.ready.send(Err("no key".into()));
    let mut b = rig.sub(2).await;
    let (_, text) = b.run().await;
    assert!(text.contains("result=\"failed\">error: the sub-agent did not start: no key"));
    assert!(text.ends_with("two"));
    let shown = rig.shown().await;
    assert!(shown[1].starts_with("[failed] main-1"), "{shown:?}");
    assert!(shown[1].contains("one\nthe sub-agent did not start: no key"));
}

#[tokio::test(start_paused = true)]
async fn a_lost_sub_agent_is_reported_and_its_prompt_not_repeated() {
    let mut rig = Rig::new(1);
    rig.prompt("one").await;
    rig.prompt("two").await;
    let mut a = rig.sub(1).await;
    a.run().await;
    drop(a);
    let mut b = rig.sub(2).await;
    assert!(b.run().await.1.ends_with("\n\ntwo"));
    let shown = rig.shown().await;
    assert!(shown[1].contains(LOST), "{shown:?}");
    assert_eq!(rig.ended(), [1], "its process is seen to");

    // The same with nothing to do: only a line, and nothing fails.
    b.done(2, TurnOutcome::Answered, "2");
    rig.shown().await;
    drop(b);
    assert!(rig.shown().await[0].starts_with("[info] main-2 has ended"));
    assert_eq!(rig.view.open_prompts(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_failure_is_no_answer_and_keeps_the_partial_text() {
    let mut rig = Rig::new(1);
    rig.prompt("one").await;
    let mut a = rig.sub(1).await;
    let (job, _) = a.run().await;
    let message = "HTTP 500".to_string();
    a.done(job, TurnOutcome::Failed { message }, "half");
    let shown = rig.shown().await;
    assert!(shown[0].starts_with("[failed] main-1"));
    assert!(shown[0].ends_with("one\nHTTP 500\npartial answer:\nhalf"));
    rig.prompt("two").await;
    assert_eq!(a.run().await.1, "two", "it is reused");
}

#[tokio::test(start_paused = true)]
async fn esc_drops_what_waits_and_takes_the_latest_users_prompt_first() {
    let mut rig = Rig::new(3);
    let peer = AgentId::new();
    rig.prompt("one").await;
    rig.prompt("two").await;
    rig.peer(&peer, "theirs").await;
    rig.prompt("three").await;
    rig.send(AgentInput::ClearHistory).await;
    let mut subs = [rig.sub(1).await, rig.sub(2).await, rig.sub(3).await];
    for sub in &mut subs {
        sub.run().await;
    }
    rig.shown().await;

    rig.send(AgentInput::Cancel).await;
    assert_eq!(
        rig.shown().await,
        [
            "[info] 2 queued lines dropped (still in the input history)",
            "[info] cancelling main-2"
        ]
    );
    assert_eq!(subs[1].from_main.try_recv(), Ok(ToSub::Cancel { job: 2 }));
    rig.send(AgentInput::Cancel).await;
    assert_eq!(rig.shown().await, ["[info] cancelling main-1"]);
    rig.send(AgentInput::Cancel).await;
    assert!(rig.shown().await[0].contains("main-2 is still stopping"));
    assert!(nothing(&mut subs[2]), "the peer's prompt is not next yet");

    subs[1].done(2, TurnOutcome::Cancelled, "");
    subs[0].done(1, TurnOutcome::Cancelled, "half");
    let shown = rig.shown().await;
    assert_eq!(shown[0], "[info] main-2: cancelled by user · two");
    assert!(shown[1].ends_with("partial answer:\nhalf"));
    rig.send(AgentInput::Cancel).await;
    assert_eq!(rig.shown().await, ["[info] cancelling main-3"]);
    subs[2].done(3, TurnOutcome::Cancelled, "");
    rig.shown().await;
    rig.send(AgentInput::Cancel).await;
    assert_eq!(rig.shown().await, ["[info] nothing to cancel"]);
    assert_eq!(rig.view.open_prompts(), 0);
    assert!(rig.ended().is_empty(), "all of them stay usable");
}

#[tokio::test(start_paused = true)]
async fn a_prompt_is_cancelled_before_its_sub_agent_is_ready() {
    let mut rig = Rig::new(1);
    rig.prompt("one").await;
    let fake = rig.born.recv().await.unwrap();
    rig.send(AgentInput::Cancel).await;
    assert_eq!(
        rig.shown().await,
        ["[info] main-1: cancelled by user · one"]
    );
    assert!(fake.ready.is_closed(), "the start is given up");
    rig.prompt("two").await;
    assert!(rig.sub(2).await.run().await.1.ends_with("two"));
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_crosses_the_cancellation_counts() {
    let mut rig = Rig::new(1);
    rig.prompt("one").await;
    let mut a = rig.sub(1).await;
    let (job, _) = a.run().await;
    rig.send(AgentInput::Cancel).await;
    a.done(job, TurnOutcome::Answered, "just in time");
    assert!(rig.shown().await[1].ends_with("just in time"));
    // And the time limit is off.
    tokio::time::sleep(CANCEL_LIMIT * 2).await;
    assert!(rig.shown().await.is_empty() && rig.ended().is_empty());
}

#[tokio::test(start_paused = true)]
async fn one_that_does_not_stop_is_ended() {
    let mut rig = Rig::new(1);
    rig.prompt("one").await;
    rig.prompt("kept?").await;
    let mut a = rig.sub(13).await;
    a.run().await;
    rig.send(AgentInput::Cancel).await;
    rig.shown().await;
    rig.prompt("two").await;
    tokio::time::sleep(CANCEL_LIMIT - Duration::from_millis(100)).await;
    assert_eq!(rig.shown().await, ["[queued] two"]);
    assert!(rig.ended().is_empty());
    let mut b = rig.sub(2).await;
    assert!(b.run().await.1.ends_with("two"));
    let shown = rig.shown().await;
    assert_eq!(shown[0], "[info] main-1: cancelled by user · one");
    assert!(shown[1].contains("did not stop within 10 s"));
    assert_eq!(shown[2], "[error] main-1 could not be ended (pid 13)");
}

#[tokio::test(start_paused = true)]
async fn a_backend_with_a_session_of_its_own_is_replaced_after_a_cancel() {
    let mut rig = Rig::with(1, |setup| setup.reuse_after_cancel = false);
    rig.prompt("one").await;
    let mut a = rig.sub(1).await;
    let (job, _) = a.run().await;
    rig.send(AgentInput::Cancel).await;
    a.done(job, TurnOutcome::Cancelled, "");
    rig.prompt("two").await;
    assert!(rig.sub(2).await.run().await.1.ends_with("two"));
    assert_eq!(rig.ended(), [1]);
}

#[tokio::test(start_paused = true)]
async fn the_user_decides_unless_a_rule_or_auto_does() {
    let config = crate::config::PermissionsConfig {
        allow: vec!["bash(ls:*)".into()],
        deny: vec!["bash(rm:*)".into()],
        ..Default::default()
    };
    let rules = Arc::new(Ruleset::from_config(&config));
    let mut rig = Rig::with(1, |setup| setup.permissions = rules);
    rig.prompt("one").await;
    let mut a = rig.sub(1).await;
    let (job, _) = a.run().await;
    let answer = |request, approved| Some(ToSub::Answer { request, approved });

    a.ask(1, job, "rm x");
    assert_eq!(a.from_main.recv().await, answer(1, false));
    a.ask(2, job, "ls");
    assert_eq!(a.from_main.recv().await, answer(2, true));
    let shown = rig.shown().await;
    assert!(shown[0].contains("main-1: bash denied by permission rule"));
    assert!(shown[1].starts_with("[tool-call] main-1 bash {"));

    for (request, verdict, approved) in [(3, Verdict::Yes, true), (4, Verdict::No, false)] {
        a.ask(request, job, "make");
        let question = rig.approvals.recv().await.unwrap();
        assert_eq!(question.asker.as_deref(), Some("main-1"));
        assert!(rig.rows()[0].contains("waiting for approval") || request == 3);
        question.response.send(verdict).unwrap();
        assert_eq!(a.from_main.recv().await, answer(request, approved));
    }
    // An answer channel that is dropped is no yes.
    a.ask(5, job, "make");
    drop(rig.approvals.recv().await);
    assert_eq!(a.from_main.recv().await, answer(5, false));

    rig.auto.store(true, Ordering::SeqCst);
    a.ask(6, job, "make");
    assert_eq!(a.from_main.recv().await, answer(6, true));
    a.ask(7, job, "rm x");
    assert_eq!(a.from_main.recv().await, answer(7, false), "deny is final");
    a.ask(8, job + 1, "ls");
    assert_eq!(a.from_main.recv().await, answer(8, false), "not its job");
    assert!(rig.approvals.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn esc_at_a_question_cancels_the_one_that_asked() {
    let mut rig = Rig::new(2);
    rig.prompt("one").await;
    rig.prompt("two").await;
    rig.prompt("three").await;
    let (mut a, mut b) = (rig.sub(1).await, rig.sub(2).await);
    let (job, _) = a.run().await;
    b.run().await;
    a.ask(1, job, "make");
    let question = rig.approvals.recv().await.unwrap();
    question.response.send(Verdict::Cancel).unwrap();
    assert_eq!(a.from_main.recv().await, Some(ToSub::Cancel { job }));
    assert!(nothing(&mut b));
    // One more question from it needs nobody.
    a.ask(2, job, "make");
    let refused = ToSub::Answer {
        request: 2,
        approved: false,
    };
    assert_eq!(a.from_main.recv().await, Some(refused));
    a.done(job, TurnOutcome::Cancelled, "");
    assert!(a.run().await.1.ends_with("three"), "what waits is kept");
}

#[tokio::test(start_paused = true)]
async fn a_question_is_withdrawn_with_its_prompt() {
    let mut rig = Rig::new(1);
    rig.prompt("one").await;
    let mut a = rig.sub(1).await;
    let (job, _) = a.run().await;
    a.ask(1, job, "make");
    let question = rig.approvals.recv().await.unwrap();
    drop(a);
    rig.settle().await;
    assert!(question.response.is_closed());
    assert!(rig.shown().await[0].contains(LOST));
}

#[tokio::test(start_paused = true)]
async fn an_own_sub_agent_gives_the_main_agent_no_work() {
    let mut rig = Rig::new(4);
    rig.prompt("one").await;
    let mut a = rig.sub(1).await;
    a.run().await;
    rig.peer(&a.id.clone(), "do it for me").await;
    assert!(rig.shown().await[0].contains("was refused"));
    assert!(rig.none_born());
    assert_eq!(rig.view.open_prompts(), 1);
}

#[tokio::test]
async fn a_peer_gets_the_answer_with_its_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("reply.sock");
    let mut server = IpcServer::bind(socket.clone()).await.unwrap();
    let mut replies = server.take_rx().unwrap();
    let mut rig = Rig::new(1);
    for text in ["fails", "never runs"] {
        rig.send(AgentInput::PeerPrompt {
            from: AgentId::new(),
            from_name: Some("kid".into()),
            text: text.into(),
            reply_to: Some(socket.clone()),
        })
        .await;
    }
    let mut a = rig.sub(1).await;
    let (job, text) = a.run().await;
    assert!(text.starts_with("[peer prompt from kid (agent-"));
    let message = "HTTP 500".to_string();
    let failed = TurnOutcome::Failed { message };
    a.done(job, failed.clone(), "");
    a.run().await;
    // The session ends with the second one still open.
    rig.input = None;
    rig.task.await.unwrap();
    let mut outcomes = Vec::new();
    for _ in 0..2 {
        match replies.recv().await {
            Some(IpcMessage::PromptReply { outcome, .. }) => outcomes.extend(outcome),
            other => panic!("{other:?}"),
        }
    }
    assert!(outcomes.contains(&failed) && outcomes.contains(&TurnOutcome::Cancelled));
}

#[tokio::test(start_paused = true)]
async fn the_end_of_the_session_leaves_nobody_behind() {
    let mut rig = Rig::new(2);
    rig.prompt("one").await;
    rig.prompt("two").await;
    rig.prompt("three").await;
    let (mut a, mut b) = (rig.sub(1).await, rig.sub(2).await);
    let (job, _) = a.run().await;
    b.run().await;
    rig.shown().await;
    a.done(job, TurnOutcome::Answered, "last words");
    rig.settle().await;
    rig.input = None;
    let task = std::mem::replace(&mut rig.task, tokio::spawn(async {}));
    task.await.unwrap();
    let shown = rig.shown().await;
    assert!(shown[0].ends_with("last words"));
    assert_eq!(shown[1], "[info] 2 prompts in progress stopped");
    assert_eq!(rig.ended(), [1, 2]);
    assert!(b.from_main.recv().await.is_none(), "its link is dropped");
    assert_eq!(rig.view.open_prompts(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_note_belongs_where_it_was_entered() {
    let mut rig = Rig::new(4);
    let note = |text: &str| AgentInput::Context {
        text: text.into(),
        source: ContextSource::Shell {
            command: "ls".into(),
            status: "exit 0".into(),
        },
    };
    rig.prompt("one").await;
    rig.send(note("before")).await;
    rig.send(AgentInput::ClearHistory).await;
    rig.send(note("after")).await;
    let mut a = rig.sub(1).await;
    a.answer("1").await;
    rig.settle().await;
    rig.prompt("two").await;
    let (_, text) = rig.sub(2).await.run().await;
    assert!(text.contains("<note>after</note>") && !text.contains("before"));
}

#[test]
fn members_are_told_by_their_name() {
    let id: AgentId = "agent-01ABCDWXYZ".parse().unwrap();
    let view = TeamView::new(None, &id, Vec::new());
    for (name, member) in [
        (Some("sub-wxyz-1"), true),
        (Some("sub-wxyz-12"), true),
        (Some("sub-wxyz-"), false),
        (Some("sub-wxyz-1b"), false),
        (Some("sub-other-1"), false),
        (None, false),
    ] {
        assert_eq!(view.is_member(name), member, "{name:?}");
    }
}

#[test]
fn the_number_that_waits_survives_a_narrow_terminal() {
    let view = TeamView::new(Some("m"), &AgentId::new(), Vec::new());
    *view.board() = Board {
        rows: vec![BoardRow {
            name: "a-rather-long-name-1".into(),
            since: Instant::now(),
            phase: None,
        }],
        waiting: 3,
    };
    let rows = view.rows(|_| Some("tool bash".into()), 40, '*');
    assert!(rows[0].ends_with(" [3 waiting]"), "{rows:?}");
    assert!(crate::editor::str_display_width(&rows[0]) <= 40);
    let rows = view.rows(|_| Some("tool bash".into()), 100, '*');
    assert!(rows[0].contains("tool bash"));
}

#[tokio::test]
async fn the_rule_about_an_agent_holds_when_a_sub_agent_uses_its_id() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("w.sock");
    std::fs::write(&socket, "").unwrap();
    let entry = crate::ipc::registry::testing::entry(std::process::id(), &socket);
    let _registered = crate::ipc::registry::RegistryHandle::register(dir.path(), &entry)
        .await
        .unwrap();
    let rules = Ruleset::from_config(&crate::config::PermissionsConfig {
        deny: vec!["send_to(test)".into()],
        ..Default::default()
    });
    let mut rig = Rig::with(1, |setup| {
        setup.permissions = Arc::new(rules);
        setup.registry_dir = dir.path().to_path_buf();
    });
    rig.prompt("one").await;
    let mut a = rig.sub(1).await;
    let (job, _) = a.run().await;
    a.to_main
        .send(ToMain::Ask {
            request: 1,
            job,
            tool: "send_to".into(),
            args: serde_json::json!({ "peer": entry.id.as_str(), "text": "hi" }),
        })
        .unwrap();
    match a.from_main.recv().await {
        Some(ToSub::Answer { approved, .. }) => assert!(!approved),
        other => panic!("{other:?}"),
    }
    assert!(rig.shown().await[0].contains("denied by permission rule: send_to(test)"));
}

/// A process this one is not the parent of, so that ending it makes its pid
/// disappear instead of leaving a zombie.
fn stray_process(script: &str) -> u32 {
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("({script}) >/dev/null 2>&1 & echo $!"))
        .output()
        .unwrap();
    let pid = String::from_utf8(out.stdout).unwrap();
    pid.trim().parse().unwrap()
}

#[tokio::test]
async fn a_sub_agent_is_asked_to_end_and_killed_if_it_does_not() {
    let polite = stray_process("exec sleep 60");
    assert!(end_process(polite, END_LIMIT).await);
    assert!(!pid_alive(polite));

    let deaf = stray_process("trap '' TERM; while :; do sleep 0.1; done");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(end_process(deaf, Duration::from_millis(300)).await);
    assert!(!pid_alive(deaf));
}

#[tokio::test]
async fn a_peer_is_told_of_an_answer_that_was_cut_off_on_the_way() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("reply.sock");
    let mut server = IpcServer::bind(socket.clone()).await.unwrap();
    let mut replies = server.take_rx().unwrap();
    let mut rig = Rig::new(1);
    rig.send(AgentInput::PeerPrompt {
        from: AgentId::new(),
        from_name: None,
        text: "go".into(),
        reply_to: Some(socket),
    })
    .await;
    let mut a = rig.sub(1).await;
    let (job, _) = a.run().await;
    let message = "at the limit".to_string();
    a.to_main.send(ToMain::CutOff { message }).unwrap();
    a.done(job, TurnOutcome::Answered, "1");
    match replies.recv().await {
        Some(IpcMessage::PromptReply { text, cut_off, .. }) => {
            assert_eq!(
                (text.as_str(), &cut_off[..]),
                ("1", &["at the limit".into()][..])
            );
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_cut_off_answer_is_shown_while_the_prompt_goes_on() {
    let mut rig = Rig::new(4);
    rig.prompt("one").await;
    let mut a = rig.sub(1).await;
    let (job, _) = a.run().await;
    let message = "at the limit".to_string();
    a.to_main.send(ToMain::CutOff { message }).unwrap();
    assert_eq!(rig.shown().await, ["[info] main-1: at the limit"]);
    a.done(job, TurnOutcome::Answered, "1");
    assert!(rig.shown().await[0].starts_with("[answer] main-1"));
}
