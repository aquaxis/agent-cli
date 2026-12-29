//! Task 22 pins: every `/send` delivery leaves with this session's own
//! id as its sender. The resolved peer supplies the socket and the name
//! in the confirmation — never the `from` field, which the target would
//! otherwise read as its own message. The first pin exercises the shipped
//! builder, the second the report and the ask on the wire (a mock peer
//! sees this session's id as the sender of both), and the third bounds
//! the source so a revert to `p.id` (or to building the message by hand
//! with the peer's id) cannot pass silently.
use super::*;

#[test]
fn send_prompt_message_is_sent_by_this_session() {
    // The prompt message: the sender is `own_id` and its display name, and
    // no reply socket (a fire-and-forget `/send`, never an ask).
    let own_id = AgentId::new();
    let msg = send_prompt_message(
        &own_id,
        Some("parent"),
        "what did the build say?".to_string(),
    );
    match msg {
        crate::ipc::IpcMessage::Prompt {
            from,
            from_name,
            text,
            reply_to,
        } => {
            assert_eq!(from, own_id, "the prompt is sent by this session");
            assert_eq!(from_name.as_deref(), Some("parent"));
            assert_eq!(text, "what did the build say?");
            assert_eq!(reply_to, None, "a plain /send expects no answer");
        }
        other => panic!("send_prompt_message built {other:?}, not a Prompt"),
    }
    // No name to show: the message still leaves with this session's id.
    let msg = send_prompt_message(&own_id, None, "ping".to_string());
    match msg {
        crate::ipc::IpcMessage::Prompt {
            from, from_name, ..
        } => {
            assert_eq!(from, own_id);
            assert_eq!(from_name, None);
        }
        other => panic!("send_prompt_message built {other:?}, not a Prompt"),
    }
}

/// A headless peer standing in for the resolved target: it accepts every
/// message the `IpcServer` acknowledges (Prompt, Context) and records the
/// id each one claims as its sender, so a delivery that carried the
/// target's own id (the old `p.id` behaviour) is caught on the wire
/// rather than by reading the source.
async fn mock_peer(
    registry_dir: &Path,
    name: &str,
) -> (
    tokio::sync::mpsc::Receiver<crate::ipc::IpcMessage>,
    crate::id::AgentId,
) {
    let socket = registry_dir.join(format!("{}.sock", AgentId::new()));
    let server = crate::ipc::server::IpcServer::bind(socket).await.unwrap();
    register_peer(registry_dir, name, server)
}

/// Make `server` the peer called `name`.
fn register_peer(
    registry_dir: &Path,
    name: &str,
    mut server: crate::ipc::server::IpcServer,
) -> (
    tokio::sync::mpsc::Receiver<crate::ipc::IpcMessage>,
    crate::id::AgentId,
) {
    let id = AgentId::new();
    let socket = server.socket_path.clone();
    let rx = server.take_rx().unwrap();
    // The server must outlive this helper: its `Drop` deletes the socket
    // file, and `list_entries` prunes an entry whose socket is gone (the
    // peer would not resolve). Leaked, not spawned: the accept loop needs
    // no driving, and the TempDir removes the socket file at the end.
    std::mem::forget(server);
    let entry = crate::ipc::registry::RegistryEntry {
        id: id.clone(),
        name: Some(name.into()),
        group: None,
        pid: std::process::id(),
        started_at: chrono::Utc::now(),
        provider: "mock".into(),
        model: "mock".into(),
        socket,
        persona: None,
        ancestors: Vec::new(),
        turn: None,
    };
    std::fs::write(
        registry_dir.join(format!("{}.json", entry.id.as_str())),
        serde_json::to_vec_pretty(&entry).unwrap(),
    )
    .unwrap();
    (rx, id)
}

#[tokio::test]
async fn a_report_and_an_ask_reach_the_peer_named_as_this_session() {
    // On the wire: the peer that receives a `/send --report` and a
    // `/send --ask` must see this session's own id as the sender of both
    // — the ask's reply socket (`reply_to`) is the ask's own business,
    // but the `from` field is this session. The old code passed the
    // resolved target's `p.id`, so the peer read its own message.
    let dir = tempfile::TempDir::new().unwrap();
    let registry_dir = dir.path().to_path_buf();
    let (mut seen_rx, peer_id) = mock_peer(&registry_dir, "kid").await;
    let own_id = AgentId::new();

    // The report: fire-and-forget, the function returns once the peer
    // has acked it. A report never hands a runner back.
    match send_to_peer(
        "kid --report the build is green",
        &registry_dir,
        &own_id,
        Some("parent"),
        false,
    )
    .await
    {
        CommandResult::Continue => {}
        other => panic!("a report returned {other:?}, not Continue"),
    }
    // The ask: hands the runner back for the loop to poll.
    let ask = match send_to_peer(
        "kid --ask what did the build say?",
        &registry_dir,
        &own_id,
        Some("parent"),
        false,
    )
    .await
    {
        CommandResult::SpawnedAsk(run) => Some(run),
        other => panic!("an ask returned {other:?}, not SpawnedAsk"),
    };

    // Both messages the peer saw, in arrival order: the Context (the
    // report) first, then the Prompt (the ask) with its reply socket.
    let report = tokio::time::timeout(std::time::Duration::from_secs(5), seen_rx.recv())
        .await
        .unwrap()
        .expect("the peer saw the report");
    let ask_msg = tokio::time::timeout(std::time::Duration::from_secs(5), seen_rx.recv())
        .await
        .unwrap()
        .expect("the peer saw the ask");
    match (report, ask_msg) {
        (
            crate::ipc::IpcMessage::Context { from, text, .. },
            crate::ipc::IpcMessage::Prompt {
                from: ask_from,
                reply_to,
                text: ask_text,
                ..
            },
        ) => {
            assert_ne!(
                from, peer_id,
                "the report never carries the target's own id"
            );
            assert_eq!(from, own_id, "the report is sent by this session");
            assert_eq!(text, "the build is green");
            assert_ne!(ask_from, peer_id, "the ask never carries the target's id");
            assert_eq!(ask_from, own_id, "the ask is sent by this session");
            assert_eq!(ask_text, "what did the build say?");
            assert!(reply_to.is_some(), "an ask carries its own reply socket");
        }
        (report, ask_msg) => {
            panic!("the peer saw {report:?} then {ask_msg:?}, not a Context then a Prompt")
        }
    }

    // The ask's outcome: the runner waits on its reply socket, and this
    // test ends it by dropping the mock peer (the server's socket goes
    // with it) — the outcome is the disambiguated failure, never a reply.
    drop(ask);
}

/// Registers an agent that acknowledges nothing: the socket accepts the
/// connection and never answers, so whoever waits for it waits long.
fn silent_peer(registry_dir: &Path, name: &str) -> std::os::unix::net::UnixListener {
    let id = AgentId::new();
    let socket = registry_dir.join(format!("{}.sock", id.as_str()));
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let entry = crate::ipc::registry::RegistryEntry {
        id: id.clone(),
        name: Some(name.into()),
        group: None,
        pid: std::process::id(),
        started_at: chrono::Utc::now(),
        provider: "mock".into(),
        model: "mock".into(),
        socket,
        persona: None,
        ancestors: Vec::new(),
        turn: None,
    };
    std::fs::write(
        registry_dir.join(format!("{}.json", id.as_str())),
        serde_json::to_vec_pretty(&entry).unwrap(),
    )
    .unwrap();
    listener
}

#[tokio::test]
async fn in_raw_mode_no_command_waits_for_another_process() {
    // The loop that awaits the command is the one that reads the keys, so
    // the waiting part has to come back as work to run elsewhere.
    let dir = tempfile::TempDir::new().unwrap();
    let _peer = silent_peer(dir.path(), "kid");
    let own_id = AgentId::new();
    let bound = std::time::Duration::from_secs(1);
    for arg in ["kid hello", "--report kid hello"] {
        let result =
            tokio::time::timeout(bound, send_to_peer(arg, dir.path(), &own_id, None, true))
                .await
                .expect("/send returns at once");
        assert!(matches!(result, CommandResult::Background(_)), "{arg}");
    }
    let result = tokio::time::timeout(bound, stop_peer_cmd("kid", dir.path(), true))
        .await
        .expect("/stop returns at once");
    assert!(matches!(result, CommandResult::Background(_)));
    // A usage error has nothing to wait for.
    assert!(matches!(
        stop_peer_cmd("  ", dir.path(), true).await,
        CommandResult::Continue
    ));
}

#[tokio::test]
async fn a_background_command_ends_with_its_report() {
    let dir = tempfile::TempDir::new().unwrap();
    let (_seen_rx, peer_id) = mock_peer(dir.path(), "kid").await;
    let own_id = AgentId::new();
    let CommandResult::Background(command) =
        send_to_peer("kid hello", dir.path(), &own_id, None, true).await
    else {
        panic!("not handed over");
    };
    assert_eq!(
        command.0.await,
        Report::done(format!("delivered to {peer_id}"))
    );
    let CommandResult::Background(command) = stop_peer_cmd("nobody", dir.path(), true).await else {
        panic!("not handed over");
    };
    let report = command.0.await;
    assert!(report.failed && report.text.starts_with("[stop] "));
}

/// What the peer answered decides, not that it answered.
#[tokio::test]
async fn a_refused_send_is_not_reported_as_delivered() {
    let dir = tempfile::TempDir::new().unwrap();
    let server = crate::ipc::server::IpcServer::bind_refusing(
        dir.path().join("kid.sock"),
        "this agent works for another".into(),
    )
    .await
    .unwrap();
    let (_seen_rx, peer_id) = register_peer(dir.path(), "kid", server);
    let CommandResult::Background(command) =
        send_to_peer("kid hello", dir.path(), &AgentId::new(), None, true).await
    else {
        panic!("not handed over");
    };
    assert_eq!(
        command.0.await,
        Report::failed(format!(
            "[error] {peer_id} refused: this agent works for another"
        ))
    );
}

#[test]
fn a_custom_name_resolves_exactly_then_by_a_prefix_of_one() {
    let names = ["deploy", "deliver", "review", "rev"];
    let find = |cmd| match_custom(cmd, names.into_iter());
    assert_eq!(find("rev"), CustomMatch::Exact(3));
    assert_eq!(find("revi"), CustomMatch::Prefix(2));
    assert_eq!(find("de"), CustomMatch::Ambiguous(vec![0, 1]));
    assert_eq!(find("nope"), CustomMatch::Unknown);
}

#[tokio::test]
async fn the_raw_loops_outlet_never_waits() {
    // The agent reads nothing while a turn runs.
    let (tx, mut rx) = mpsc::unbounded_channel::<AgentInput>();
    for i in 0..100 {
        tx.deliver(AgentInput::UserPrompt(i.to_string()))
            .await
            .unwrap();
    }
    assert!(matches!(rx.try_recv(), Ok(AgentInput::UserPrompt(s)) if s == "0"));
    drop(rx);
    assert!(tx.deliver(AgentInput::Cancel).await.is_err());
}

#[test]
fn the_report_and_ask_arms_send_with_the_owners_id() {
    // The report and the ask go out with `own_id` too: a revert to
    // `p.id` (the resolved target) would send the report or the ask as
    // if the peer had addressed itself. Bound on the shipped source.
    let src = include_str!("../../../src/app/slash.rs");
    let send = src
        .find("pub(super) async fn send_to_peer")
        .expect("send_to_peer");
    let report = send
        + src[send..]
            .find("Delivery::Report => {")
            .expect("the report arm");
    let ask = send + src[send..].find("Delivery::Ask => {").expect("the ask arm");
    assert!(
        src[report..ask].contains("deliver_report(own_id,"),
        "the report leaves with this session's own id"
    );
    assert!(
        src[ask..].contains("PeerAsk::spawn(\n                    own_id,"),
        "the ask leaves with this session's own id"
    );
    // The prompt arm uses the builder, which the first pin already bound
    // to `own_id`; building the message by hand with the peer's id here
    // would leave the builder with no caller.
    let prompt = send
        + src[send..]
            .find("Delivery::Prompt => {")
            .expect("the prompt arm");
    assert!(
        src[prompt..report].contains("send_prompt_message(own_id, own_name, text)"),
        "the prompt arm uses the owner-built message"
    );
    // And it is handed this session's id in the raw loop's dispatch.
    let dispatch = src.find("send_to_peer(").expect("the dispatch call");
    assert!(
        src[dispatch..dispatch + 400]
            .contains("&state.id,\n                state.name.as_deref(),"),
        "the caller passes this session's id and display name"
    );
}
