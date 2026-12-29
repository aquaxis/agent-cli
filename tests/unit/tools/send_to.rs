use super::*;
use crate::id::AgentId;
use crate::ipc::server::IpcServer;
use crate::ipc::IpcMessage;
use crate::tools::ToolCtx;
use std::path::PathBuf;
use tempfile::TempDir;

impl PeerAsk {
    /// An ask whose outcome arrives on `result_rx` — the seam the tests use
    /// to stand in for the socket runner.
    pub(crate) fn from_channel(
        label: &str,
        result_rx: tokio::sync::mpsc::Receiver<std::result::Result<String, String>>,
    ) -> Self {
        Self {
            label: label.to_string(),
            result_rx,
        }
    }
}

impl PendingAsks {
    /// How many asks this holds, counting an outcome already taken off a
    /// receiver but not yet handed out. Nothing outside the tests counts the
    /// set — the loop arms its select on `is_empty`.
    pub(crate) fn len(&self) -> usize {
        self.asks.len() + usize::from(self.taken.is_some())
    }
}

fn build_ctx(registry_dir: &Path) -> ToolCtx {
    crate::tools::tests::test_ctx_in(registry_dir.to_path_buf())
}

/// Write a registry entry JSON file manually (without RegistryHandle, so it
/// is not cleaned up by Drop when the setup function returns).
fn write_registry_entry(dir: &Path, entry: &crate::ipc::registry::RegistryEntry) {
    let meta_path = dir.join(format!("{}.json", entry.id.as_str()));
    let raw = serde_json::to_vec_pretty(entry).unwrap();
    std::fs::write(&meta_path, raw).unwrap();
}

#[test]
fn reply_failure_disambiguates_by_registry() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().to_path_buf();

    // A peer that resolves (socket file present, our own pid): the plain
    // timeout text stands on its own.
    let entry = make_entry(path.clone(), std::process::id());
    write_registry_entry(&path, &entry);
    assert_eq!(
        disambiguate_reply_failure(
            "timed out waiting for reply after 120s",
            &path,
            entry.id.as_str()
        ),
        "timed out waiting for reply after 120s"
    );

    // A peer that does not resolve: the message names the gap.
    assert_eq!(
        disambiguate_reply_failure(
            "reply channel closed without response",
            &path,
            "no-such-peer",
        ),
        "peer no-such-peer stopped before replying (reply channel closed without response)"
    );
    let _ = std::fs::remove_file(&entry.socket);
}

fn make_entry(dir: PathBuf, pid: u32) -> crate::ipc::registry::RegistryEntry {
    use crate::ipc::registry::RegistryEntry;
    use chrono::Utc;
    let id = AgentId::new();
    let socket = dir.join(format!("{}.sock", id.as_str()));
    std::fs::write(&socket, b"").unwrap();
    RegistryEntry {
        id,
        name: Some("peer".into()),
        group: None,
        pid,
        started_at: Utc::now(),
        provider: "ollama".into(),
        model: "m".into(),
        socket,
        persona: None,
        ancestors: Vec::new(),
        turn: None,
    }
}

/// Create a mock peer: bind an IpcServer, register a registry entry,
/// spawn a task that receives a Prompt and sends a PromptReply to the
/// specified reply_to socket.
async fn setup_mock_peer_with_reply(
    registry_dir: &Path,
    name: &str,
    reply_text: &str,
    outcome: Option<crate::ipc::TurnOutcome>,
    cut_off: Vec<String>,
) -> crate::ipc::registry::RegistryEntry {
    use crate::ipc::registry::RegistryEntry;
    use chrono::Utc;

    let id = AgentId::new();
    let socket_path = registry_dir.join(format!("{}.sock", id.as_str()));
    let mut server = IpcServer::bind(socket_path.clone()).await.unwrap();
    let mut rx = server.take_rx().unwrap();

    let reply_text = reply_text.to_string();
    tokio::spawn(async move {
        let _server = server;
        if let Some(IpcMessage::Prompt {
            reply_to: Some(reply_socket),
            ..
        }) = rx.recv().await
        {
            let reply = IpcMessage::PromptReply {
                from: AgentId::new(),
                text: reply_text,
                outcome,
                cut_off,
            };
            let _ = client::send(&reply_socket, &reply).await;
        }
    });

    let entry = RegistryEntry {
        id: id.clone(),
        name: Some(name.into()),
        group: None,
        pid: std::process::id(),
        started_at: Utc::now(),
        provider: "mock".into(),
        model: "mock".into(),
        socket: socket_path,
        persona: None,
        ancestors: Vec::new(),
        turn: None,
    };
    write_registry_entry(registry_dir, &entry);
    entry
}

/// Only an answer is a success: a failed or a cancelled turn comes back as
/// an error with the text the peer gave.
#[tokio::test]
async fn an_ask_whose_turn_did_not_answer_is_an_error() {
    use crate::ipc::TurnOutcome;
    for outcome in [
        TurnOutcome::Failed {
            message: "401".into(),
        },
        TurnOutcome::Cancelled,
    ] {
        let dir = TempDir::new().unwrap();
        let why = outcome.reply_text("");
        setup_mock_peer_with_reply(dir.path(), "broken", &why, Some(outcome), Vec::new()).await;
        let got = ask_peer_once(&AgentId::new(), dir.path(), "broken", "hello").await;
        assert_eq!(got, Err(why));
    }
}

#[tokio::test]
async fn an_ask_names_the_answers_that_were_cut_off_before_the_reply() {
    let dir = TempDir::new().unwrap();
    let notices = vec!["at the limit".to_string()];
    setup_mock_peer_with_reply(dir.path(), "peer", "done", None, notices).await;
    let got = ask_peer_once(&AgentId::new(), dir.path(), "peer", "hello").await;
    assert_eq!(got, Ok("warning: at the limit\nreply:\ndone".to_string()));
}

/// Create a mock peer that does NOT send a reply (for fire-and-forget test).
async fn setup_mock_peer_no_reply(
    registry_dir: &Path,
    name: &str,
) -> crate::ipc::registry::RegistryEntry {
    use crate::ipc::registry::RegistryEntry;
    use chrono::Utc;

    let id = AgentId::new();
    let socket_path = registry_dir.join(format!("{}.sock", id.as_str()));
    let mut server = IpcServer::bind(socket_path.clone()).await.unwrap();
    let mut rx = server.take_rx().unwrap();

    tokio::spawn(async move {
        let _server = server;
        let _ = rx.recv().await;
    });

    let entry = RegistryEntry {
        id: id.clone(),
        name: Some(name.into()),
        group: None,
        pid: std::process::id(),
        started_at: Utc::now(),
        provider: "mock".into(),
        model: "mock".into(),
        socket: socket_path,
        persona: None,
        ancestors: Vec::new(),
        turn: None,
    };
    write_registry_entry(registry_dir, &entry);
    entry
}

#[test]
fn the_delivery_is_chosen_by_the_sender_with_the_old_flag_still_working() {
    assert_eq!(Delivery::resolve(None, false).unwrap(), Delivery::Prompt);
    // The deprecated flag keeps its meaning for calls written before
    // `delivery` existed.
    assert_eq!(Delivery::resolve(None, true).unwrap(), Delivery::Ask);
    assert_eq!(
        Delivery::resolve(Some("prompt"), true).unwrap(),
        Delivery::Prompt
    );
    assert_eq!(
        Delivery::resolve(Some("report"), false).unwrap(),
        Delivery::Report
    );
    assert_eq!(
        Delivery::resolve(Some("ask"), false).unwrap(),
        Delivery::Ask
    );
    assert_eq!(
        Delivery::resolve(Some(" report "), false).unwrap(),
        Delivery::Report
    );
    assert_eq!(Delivery::resolve(Some(""), true).unwrap(), Delivery::Ask);
    // Guessing would be wrong: the difference is whether the peer spends a
    // turn, so an unknown value names the three valid ones.
    let err = Delivery::resolve(Some("shout"), false).unwrap_err();
    assert!(err.contains("\"shout\""), "{err}");
    for valid in ["prompt", "report", "ask"] {
        assert!(err.contains(valid), "{err}");
    }
}

/// A peer that speaks this version records the report and runs no turn.
#[tokio::test]
async fn report_delivery_sends_a_context_message() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().to_path_buf();
    let (entry, mut rx) = setup_listening_peer(&dir, "worker").await;
    write_registry_entry(&dir, &entry);

    let out = SendToTool
        .invoke(
            json!({"peer": "worker", "text": "the finished result", "delivery": "report"}),
            &build_ctx(&dir),
        )
        .await
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("runs no turn"), "{}", out.content);

    match rx.recv().await.expect("the peer received something") {
        IpcMessage::Context { text, .. } => assert_eq!(text, "the finished result"),
        other => panic!("a report must not arrive as a prompt: {other:?}"),
    }
}

#[tokio::test]
async fn prompt_delivery_still_sends_a_prompt() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().to_path_buf();
    let (entry, mut rx) = setup_listening_peer(&dir, "worker").await;
    write_registry_entry(&dir, &entry);

    let out = SendToTool
        .invoke(
            json!({"peer": "worker", "text": "do this"}),
            &build_ctx(&dir),
        )
        .await
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("as a prompt"), "{}", out.content);
    match rx.recv().await.expect("the peer received something") {
        IpcMessage::Prompt { text, reply_to, .. } => {
            assert_eq!(text, "do this");
            assert!(reply_to.is_none(), "the default is fire-and-forget");
        }
        other => panic!("expected a prompt, got {other:?}"),
    }
}

/// An older agent-cli cannot parse the context message and answers with an
/// error. The text still has to arrive, so it goes as a prompt — and the
/// result says the peer will answer it rather than only record it.
#[tokio::test]
async fn an_older_peer_falls_back_to_a_prompt() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().to_path_buf();
    let (entry, socket) = registry_entry_for(&dir, "legacy");
    write_registry_entry(&dir, &entry);

    // Stand in for a v0.16.0 peer: answer anything it cannot parse with the
    // same error the real server sends, and accept a prompt.
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_task = seen.clone();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        while let Ok((stream, _)) = listener.accept().await {
            let seen = seen_task.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut lines = BufReader::new(read_half).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let response = if line.contains(r#""kind":"context""#) {
                        seen.lock().unwrap().push("context".into());
                        r#"{"kind":"error","message":"parse error: unknown variant `context`"}"#
                            .to_string()
                    } else {
                        seen.lock().unwrap().push("prompt".into());
                        r#"{"kind":"ack","id":0}"#.to_string()
                    };
                    let _ = write_half.write_all(response.as_bytes()).await;
                    let _ = write_half.write_all(b"\n").await;
                }
            });
        }
    });

    let out = SendToTool
        .invoke(
            json!({"peer": "legacy", "text": "the result", "delivery": "report"}),
            &build_ctx(&dir),
        )
        .await
        .unwrap();
    assert!(out.ok, "the sender's turn must not fail: {}", out.content);
    assert!(out.content.contains("as a prompt"), "{}", out.content);
    assert!(
        out.content.contains("does not support report delivery"),
        "the model is told the peer will answer instead: {}",
        out.content
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["context".to_string(), "prompt".to_string()],
        "the context was tried first, then the prompt"
    );
}

/// A registry entry and its socket path, without a server behind it.
fn registry_entry_for(
    dir: &std::path::Path,
    name: &str,
) -> (crate::ipc::registry::RegistryEntry, PathBuf) {
    use crate::ipc::registry::RegistryEntry;
    use chrono::Utc;
    let id = AgentId::new();
    let socket = dir.join(format!("{}.sock", id.as_str()));
    (
        RegistryEntry {
            id,
            name: Some(name.to_string()),
            group: None,
            pid: std::process::id(),
            started_at: Utc::now(),
            provider: "ollama".into(),
            model: "m".into(),
            socket: socket.clone(),
            persona: None,
            ancestors: Vec::new(),
            turn: None,
        },
        socket,
    )
}

/// A peer that accepts messages and hands them to the caller.
async fn setup_listening_peer(
    dir: &std::path::Path,
    name: &str,
) -> (
    crate::ipc::registry::RegistryEntry,
    tokio::sync::mpsc::Receiver<IpcMessage>,
) {
    let (entry, socket) = registry_entry_for(dir, name);
    let mut server = IpcServer::bind(socket).await.unwrap();
    let rx = server.take_rx().unwrap();
    // The server lives as long as the test does.
    std::mem::forget(server);
    (entry, rx)
}

#[tokio::test]
async fn peer_ask_runner_returns_the_mock_reply() {
    let dir = TempDir::new().unwrap();
    let registry_dir = dir.path().to_path_buf();
    std::fs::create_dir_all(&registry_dir).unwrap();
    let _entry = setup_mock_peer_with_reply(
        &registry_dir,
        "mock-peer",
        "hello from peer",
        None,
        Vec::new(),
    )
    .await;
    let mut ask = PeerAsk::spawn(
        &AgentId::new(),
        registry_dir,
        "mock-peer".into(),
        "hi".into(),
    );
    let result = tokio::time::timeout(Duration::from_secs(10), ask.next())
        .await
        .expect("the runner answers well within the bound")
        .expect("the runner yields a result");
    assert!(result.is_ok(), "the mock replies, got: {result:?}");
    assert_eq!(result.unwrap(), "hello from peer".to_string());
}

#[tokio::test]
async fn pending_asks_deliver_every_outcome_with_its_peer() {
    // Two asks pending at once: the second must not displace the first
    // (a replaced single slot dropped the earlier receiver and its
    // answer). Both outcomes arrive, in arrival order, each labelled.
    let (tx_a, rx_a) = tokio::sync::mpsc::channel(1);
    let (tx_b, rx_b) = tokio::sync::mpsc::channel(1);
    let mut pending = PendingAsks::default();
    pending.push(PeerAsk::from_channel("kid-a", rx_a));
    pending.push(PeerAsk::from_channel("kid-b", rx_b));
    assert_eq!(pending.len(), 2);

    tx_b.send(Ok("Hi from b".to_string())).await.unwrap();
    tx_a.send(Err("timed out".to_string())).await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(5), pending.next())
        .await
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), pending.next())
        .await
        .unwrap();
    let mut got = vec![first, second];
    got.sort_by(|x, y| x.0.cmp(&y.0));
    assert_eq!(
        got,
        vec![
            ("kid-a".to_string(), Some(Err("timed out".to_string()))),
            ("kid-b".to_string(), Some(Ok("Hi from b".to_string()))),
        ]
    );
    assert!(pending.is_empty());

    // A runner that goes away ends only its own ask.
    let (tx_c, rx_c) = tokio::sync::mpsc::channel(1);
    let (_tx_d, rx_d) = tokio::sync::mpsc::channel(1);
    pending.push(PeerAsk::from_channel("kid-c", rx_c));
    pending.push(PeerAsk::from_channel("kid-d", rx_d));
    drop(tx_c);
    let ended = tokio::time::timeout(Duration::from_secs(5), pending.next())
        .await
        .unwrap();
    assert_eq!(ended, ("kid-c".to_string(), None));
    assert_eq!(pending.len(), 1);
    assert_eq!(pending.asks[0].label(), "kid-d");
}

#[tokio::test]
async fn a_lost_select_race_keeps_the_outcome_for_the_next_call() {
    // `select!` polls every arm and runs the one it picks; the futures
    // of the arms that lost the same poll are dropped. An arm whose
    // future already took an outcome off a receiver must not lose it
    // with the dropped return value: the next call delivers it.
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let mut pending = PendingAsks::default();
    pending.push(PeerAsk::from_channel("kid-a", rx));
    tx.send(Ok("Hi from a".to_string())).await.unwrap();

    // The losing poll: an arm's future is polled, takes the outcome off
    // the receiver, and is then dropped because another arm won. The
    // arm's poll is reproduced by hand so the loss is certain on every
    // run: `select!` returns as soon as an earlier arm is Ready (with
    // `biased;`) and would not poll this arm at all.
    {
        let mut fut = std::pin::pin!(pending.next());
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        // The value is already queued, so a single poll is enough.
        let _ = std::future::Future::poll(fut.as_mut(), &mut cx);
    }
    assert!(
        !pending.is_empty(),
        "the taken outcome still counts as pending"
    );

    let (label, outcome) = tokio::time::timeout(Duration::from_secs(5), pending.next())
        .await
        .unwrap();
    assert_eq!(label, "kid-a");
    assert_eq!(outcome, Some(Ok("Hi from a".to_string())));
    assert!(pending.is_empty());
}

#[tokio::test]
async fn send_to_wait_reply_returns_response() {
    let dir = TempDir::new().unwrap();
    let registry_dir = dir.path().to_path_buf();
    std::fs::create_dir_all(&registry_dir).unwrap();

    let _entry = setup_mock_peer_with_reply(
        &registry_dir,
        "mock-peer",
        "hello from peer",
        None,
        Vec::new(),
    )
    .await;

    let tool = SendToTool;
    let ctx = build_ctx(&registry_dir);
    let args = json!({
        "peer": "mock-peer",
        "text": "hi",
        "wait_reply": true
    });

    let result = tokio::time::timeout(Duration::from_secs(10), tool.invoke(args, &ctx))
        .await
        .expect("invoke timeout");

    assert!(result.is_ok(), "invoke should succeed");
    let output = result.unwrap();
    assert!(output.ok, "output should be ok, got: {}", output.content);
    assert_eq!(output.content, "hello from peer");
}

#[tokio::test]
async fn send_to_without_wait_reply_is_fire_and_forget() {
    let dir = TempDir::new().unwrap();
    let registry_dir = dir.path().to_path_buf();
    std::fs::create_dir_all(&registry_dir).unwrap();

    let entry = setup_mock_peer_no_reply(&registry_dir, "mock-peer2").await;

    let tool = SendToTool;
    let ctx = build_ctx(&registry_dir);
    let args = json!({
        "peer": "mock-peer2",
        "text": "fire and forget"
    });

    let result = tokio::time::timeout(Duration::from_secs(10), tool.invoke(args, &ctx))
        .await
        .expect("invoke timeout");

    assert!(result.is_ok(), "invoke should succeed");
    let output = result.unwrap();
    assert!(output.ok, "output should be ok, got: {}", output.content);
    assert!(
        output.content.contains(&entry.id.to_string()),
        "output should contain peer id, got: {}",
        output.content
    );
    assert!(
        output.content.starts_with("delivered to"),
        "output should start with 'delivered to', got: {}",
        output.content
    );
}
