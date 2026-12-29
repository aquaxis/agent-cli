use super::*;
use tokio::io::AsyncWriteExt;

/// The loop with the channels around it; the test plays agent and display.
struct Rig {
    stdin: tokio::io::DuplexStream,
    prompts: mpsc::Receiver<AgentInput>,
    questions: mpsc::Sender<ApprovalRequest>,
    idle: mpsc::Sender<()>,
    task: tokio::task::JoinHandle<()>,
    _shutdown: watch::Sender<bool>,
    _dir: tempfile::TempDir,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let state = super::super::tests::build_state(dir.path());
    rig_with(dir, state, false)
}

fn rig_with(dir: tempfile::TempDir, state: Arc<ReplState>, interactive: bool) -> Rig {
    let (stdin, reader) = tokio::io::duplex(1024);
    let (input_tx, prompts) = mpsc::channel(8);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (idle, agent_idle_rx) = mpsc::channel(8);
    let (questions, approval_rx) = mpsc::channel(8);
    let channels = InputLoopChannels {
        input_tx,
        shutdown_tx: shutdown_tx.clone(),
        shutdown_rx,
        agent_idle_rx,
        approval_rx,
        turn_in_flight_rx: None,
        notice_rx: None,
    };
    Rig {
        stdin,
        prompts,
        questions,
        idle,
        task: tokio::spawn(run_input_loop_line(reader, state, channels, interactive)),
        _shutdown: shutdown_tx,
        _dir: dir,
    }
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(50)).await;
}

impl Rig {
    async fn line(&mut self, line: &str) {
        self.stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn prompt(&mut self) -> String {
        let next = tokio::time::timeout(Duration::from_secs(5), self.prompts.recv());
        match next.await.expect("a prompt arrives") {
            Some(AgentInput::UserPrompt(text)) => text,
            other => panic!("expected a prompt, got {other:?}"),
        }
    }

    async fn ask(&self) -> oneshot::Receiver<Verdict> {
        let (response, answer) = oneshot::channel();
        self.questions
            .send(ApprovalRequest {
                asker: None,
                tool_name: "bash".into(),
                args: serde_json::json!({}),
                response,
            })
            .await
            .unwrap();
        settle().await;
        answer
    }

    /// End of input, which has to end the loop.
    async fn close(self) {
        let Rig { stdin, task, .. } = self;
        drop(stdin);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the end of the input ends the loop")
            .unwrap();
    }
}

/// The turn ends with its question open. The notification of its end comes
/// before or after the loop has seen that.
#[tokio::test]
async fn after_a_withdrawn_question_the_next_line_is_a_prompt() {
    for idle_first in [true, false] {
        let mut rig = rig();
        for turn in 0..3 {
            rig.line(&format!("prompt {turn}")).await;
            assert_eq!(rig.prompt().await, format!("prompt {turn}"));
            let answer = rig.ask().await;
            if idle_first {
                rig.idle.send(()).await.unwrap();
                settle().await;
                drop(answer);
            } else {
                drop(answer);
                settle().await;
                rig.idle.send(()).await.unwrap();
            }
        }
        rig.line("y").await;
        assert_eq!(rig.prompt().await, "y");
        rig.idle.send(()).await.unwrap();
        rig.close().await;
    }
}

/// Two questions are withdrawn while the turn goes on, a third one is
/// answered, and the prompt has to wait for the end of the turn.
#[tokio::test]
async fn several_questions_of_one_turn_keep_their_answers_apart() {
    let mut rig = rig();
    rig.line("go").await;
    rig.prompt().await;
    drop(rig.ask().await);
    settle().await;
    drop(rig.ask().await);
    settle().await;
    let answer = rig.ask().await;
    rig.line("y").await;
    rig.line("next").await;
    assert_eq!(answer.await.unwrap(), Verdict::Yes);
    settle().await;
    assert!(rig.prompts.try_recv().is_err(), "the turn still runs");
    rig.idle.send(()).await.unwrap();
    assert_eq!(rig.prompt().await, "next");
    rig.idle.send(()).await.unwrap();
    rig.close().await;
}

/// On a terminal without raw mode the question's line and the indicator are
/// both at the bottom of the screen.
#[tokio::test]
async fn the_indicator_stands_still_while_a_question_is_open() {
    let sink = super::super::tests::CaptureSink::default();
    let mut indicator = super::super::tests::test_indicator(&sink);
    indicator.start();
    indicator.paint(true);
    let indicator = Arc::new(std::sync::Mutex::new(indicator));
    let state = super::super::tests::test_state_with_indicator(indicator.clone());
    let mut rig = rig_with(tempfile::tempdir().unwrap(), state, true);
    rig.line("go").await;
    rig.prompt().await;
    for withdrawn in [false, true] {
        sink.taken();
        let answer = rig.ask().await;
        assert!(!sink.taken().is_empty(), "it is erased");
        lock_indicator(&indicator).tick();
        lock_indicator(&indicator).paint(true);
        assert_eq!(sink.taken(), "", "over the question");
        if withdrawn {
            drop(answer);
            settle().await;
        } else {
            rig.line("y").await;
            assert_eq!(answer.await.unwrap(), Verdict::Yes);
            settle().await;
        }
        assert!(!sink.taken().is_empty(), "it is back");
        lock_indicator(&indicator).tick();
        assert!(!sink.taken().is_empty(), "and goes on");
    }
    rig.idle.send(()).await.unwrap();
    rig.close().await;
}

/// The question, its end, the end of the turn and a line all come at once,
/// so that the loop meets them in any order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_withdrawn_while_its_line_is_read_loses_neither() {
    for round in 0..200 {
        let mut rig = rig();
        rig.line("go").await;
        rig.prompt().await;
        let (response, answer) = oneshot::channel();
        rig.questions
            .send(ApprovalRequest {
                asker: None,
                tool_name: "bash".into(),
                args: serde_json::json!({}),
                response,
            })
            .await
            .unwrap();
        let idle = rig.idle.clone();
        let turn = tokio::spawn(async move {
            for _ in 0..round % 20 {
                tokio::task::yield_now().await;
            }
            let mut answer = answer;
            let answered = answer.try_recv().is_ok();
            drop(answer);
            idle.send(()).await.unwrap();
            answered
        });
        rig.line("second").await;
        rig.line("third").await;
        // The line was an answer if the agent got it, otherwise a prompt.
        let answered = turn.await.unwrap();
        let next = rig.prompt().await;
        if answered {
            assert_eq!(next, "third");
        } else if next == "second" {
            rig.idle.send(()).await.unwrap();
            assert_eq!(rig.prompt().await, "third");
        }
        rig.idle.send(()).await.unwrap();
        rig.close().await;
    }
}

/// A turn that ends before the loop runs again is not waited for for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_that_ends_at_once_releases_the_loop() {
    let mut rig = rig();
    for turn in 0..2000 {
        rig.line(&turn.to_string()).await;
        assert_eq!(rig.prompt().await, turn.to_string());
        rig.idle.send(()).await.unwrap();
    }
    rig.close().await;
}

/// A question of another agent's turn, asked while the loop waits for a
/// line: notifications of earlier turns do not end the wait for this one.
#[tokio::test]
async fn a_question_at_rest_waits_for_its_own_turn() {
    let mut rig = rig();
    for _ in 0..3 {
        rig.idle.send(()).await.unwrap();
    }
    let answer = rig.ask().await;
    drop(answer);
    settle().await;
    rig.line("next").await;
    settle().await;
    assert!(rig.prompts.try_recv().is_err(), "the turn still runs");
    rig.idle.send(()).await.unwrap();
    assert_eq!(rig.prompt().await, "next");
    rig.idle.send(()).await.unwrap();
    rig.close().await;
}
