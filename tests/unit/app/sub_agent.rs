use super::*;
use serde_json::json;

/// `follow_main` between a pretended main agent and a pretended agent.
struct Rig {
    main: mpsc::UnboundedSender<ToSub>,
    sent: mpsc::UnboundedReceiver<ToMain>,
    input: mpsc::Receiver<AgentInput>,
    approvals: mpsc::Sender<ApprovalRequest>,
    cancel: Arc<CancelToken>,
    shutdown: watch::Receiver<bool>,
    task: tokio::task::JoinHandle<()>,
}

fn rig() -> Rig {
    let (main, rx) = mpsc::unbounded_channel();
    let (tx, sent) = mpsc::unbounded_channel();
    let (input_tx, input) = mpsc::channel(4);
    let (approvals, approval_rx) = mpsc::channel(4);
    let (shutdown_tx, shutdown) = watch::channel(false);
    let cancel = Arc::new(CancelToken::default());
    let task = tokio::spawn(follow_main(
        MainLink { tx, rx },
        input_tx,
        approval_rx,
        cancel.clone(),
        shutdown_tx,
    ));
    Rig {
        main,
        sent,
        input,
        approvals,
        cancel,
        shutdown,
        task,
    }
}

impl Rig {
    async fn run(&mut self, job: u64) {
        let text = format!("prompt {job}");
        self.main.send(ToSub::Run { job, text }).unwrap();
        match self.input.recv().await {
            Some(AgentInput::Assigned { job: got, text }) => {
                assert_eq!((got, text), (job, format!("prompt {job}")));
            }
            other => panic!("{other:?}"),
        }
    }

    /// Put a question and return its number and where the answer comes.
    async fn ask(&mut self) -> (u64, oneshot::Receiver<Verdict>) {
        let (response, answer) = oneshot::channel();
        let request = ApprovalRequest {
            asker: None,
            tool_name: "bash".into(),
            args: json!({"command": "ls"}),
            response,
        };
        self.approvals.send(request).await.unwrap();
        match self.sent.recv().await {
            Some(ToMain::Ask { request, .. }) => (request, answer),
            other => panic!("{other:?}"),
        }
    }

    fn answer(&self, request: u64, approved: bool) {
        let answer = ToSub::Answer { request, approved };
        self.main.send(answer).unwrap();
    }
}

#[tokio::test]
async fn a_cancellation_reaches_its_own_prompt_only() {
    let mut rig = rig();
    rig.run(10).await;
    rig.main.send(ToSub::Cancel { job: 9 }).unwrap();
    rig.main.send(ToSub::Cancel { job: 11 }).unwrap();
    rig.run(11).await;
    assert!(!rig.cancel.own_cancelled(1));
    // Not begun by the agent yet, which does not matter.
    rig.main.send(ToSub::Cancel { job: 11 }).unwrap();
    // Late, for a prompt that is over.
    rig.main.send(ToSub::Cancel { job: 10 }).unwrap();
    rig.run(12).await;
    assert!(rig.cancel.own_cancelled(2));
    assert!(!rig.cancel.own_cancelled(3));
}

#[tokio::test]
async fn an_answer_counts_for_its_own_question_only() {
    let mut rig = rig();
    rig.run(1).await;
    let (first, answer) = rig.ask().await;
    rig.answer(first, true);
    assert_eq!(answer.await, Ok(Verdict::Yes));
    let (second, answer) = rig.ask().await;
    rig.answer(first, true);
    rig.answer(second + 1, true);
    rig.answer(second, false);
    assert_eq!(answer.await, Ok(Verdict::No));
}

#[tokio::test]
async fn the_end_of_the_link_stops_everything_and_approves_nothing() {
    let mut rig = rig();
    rig.run(1).await;
    let (_, answer) = rig.ask().await;
    drop(rig.main);
    assert!(answer.await.is_err(), "no answer, which is a no");
    assert!(rig.cancel.own_cancelled(1), "raised before the refusal");
    assert!(rig.cancel.own_cancelled(2), "nor does a later turn run");
    rig.task.await.unwrap();
    assert!(*rig.shutdown.borrow());
}

/// The agent's task has ended, so nobody would answer another prompt.
#[tokio::test]
async fn a_prompt_nobody_takes_ends_the_link() {
    let rig = rig();
    drop(rig.input);
    let text = String::new();
    rig.main.send(ToSub::Run { job: 1, text }).unwrap();
    rig.task.await.unwrap();
    assert!(*rig.shutdown.borrow());
}
