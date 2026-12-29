use super::*;
use tempfile::TempDir;

use crate::id::AgentId;
use crate::ipc::client;

#[tokio::test]
async fn server_receives_prompt() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.sock");
    let mut server = IpcServer::bind(path.clone()).await.unwrap();
    let mut rx = server.take_rx().expect("rx not taken yet");
    let from = AgentId::new();
    let msg = IpcMessage::Prompt {
        from: from.clone(),
        from_name: Some("tester".into()),
        text: "hello".into(),
        reply_to: None,
    };
    let resp = client::send(&path, &msg).await.unwrap();
    assert!(matches!(resp, IpcMessage::Ack { .. }));
    let received = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("recv timeout")
        .expect("channel closed");
    match received {
        IpcMessage::Prompt { text, .. } => assert_eq!(text, "hello"),
        other => panic!("unexpected message: {:?}", other),
    }
}

#[tokio::test]
async fn prompt_while_stopping_is_rejected_not_acked() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("stopping.sock");
    let mut server = IpcServer::bind(path.clone()).await.unwrap();
    let mut rx = server.take_rx().expect("rx not taken yet");
    server.stopping().store(true, Ordering::SeqCst);

    let msg = IpcMessage::Prompt {
        from: crate::id::AgentId::new(),
        from_name: None,
        text: "hello".into(),
        reply_to: None,
    };
    let resp = client::send(&path, &msg).await.unwrap();
    match resp {
        IpcMessage::Error { message } => {
            assert_eq!(message, "agent is stopping; message not accepted")
        }
        other => panic!("expected the stopping error, got {:?}", other),
    }
    // And nothing was forwarded to the agent's queue.
    let drained = tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv()).await;
    assert!(
        drained.is_err(),
        "the rejected prompt must not reach the agent's queue: {:?}",
        drained
    );
}

#[tokio::test]
async fn a_refusing_agent_takes_no_work_but_can_be_stopped() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("refusing.sock");
    let mut server = IpcServer::bind_refusing(path.clone(), "ask the other one".into())
        .await
        .unwrap();
    let mut rx = server.take_rx().unwrap();
    let from = AgentId::new();
    for msg in [
        IpcMessage::Prompt {
            from: from.clone(),
            from_name: None,
            text: "work".into(),
            reply_to: None,
        },
        IpcMessage::Context {
            from,
            from_name: None,
            text: "a result".into(),
        },
    ] {
        match client::send(&path, &msg).await.unwrap() {
            IpcMessage::Error { message } => assert_eq!(message, "ask the other one"),
            other => panic!("expected the refusal, got {other:?}"),
        }
    }
    assert!(matches!(
        client::send(&path, &IpcMessage::Ping).await.unwrap(),
        IpcMessage::Pong
    ));
    assert!(matches!(
        client::send(&path, &IpcMessage::Shutdown).await.unwrap(),
        IpcMessage::Ack { .. }
    ));
    // The queue holds what was answered normally and nothing else.
    assert!(matches!(rx.recv().await, Some(IpcMessage::Ping)));
    assert!(matches!(rx.recv().await, Some(IpcMessage::Shutdown)));
}

#[tokio::test]
async fn shutdown_is_still_acked_while_stopping() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("stopping-shutdown.sock");
    let server = IpcServer::bind(path.clone()).await.unwrap();
    server.stopping().store(true, Ordering::SeqCst);
    let resp = client::send(&path, &IpcMessage::Shutdown).await.unwrap();
    assert!(
        matches!(resp, IpcMessage::Ack { .. }),
        "Shutdown must remain ackable: {:?}",
        resp
    );
}

#[tokio::test]
async fn drop_removes_socket_file() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("drop.sock");
    {
        let _server = IpcServer::bind(path.clone()).await.unwrap();
        assert!(path.exists(), "socket should exist while server is alive");
    }
    // Brief wait: Drop is synchronous, but just in case
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !path.exists(),
        "socket file should be removed by Drop, but {} still exists",
        path.display()
    );
}

#[tokio::test]
async fn server_acks_and_forwards_shutdown() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("shutdown.sock");
    let mut server = IpcServer::bind(path.clone()).await.unwrap();
    let mut rx = server.take_rx().expect("rx not taken yet");

    let resp = client::send(&path, &IpcMessage::Shutdown).await.unwrap();
    assert!(
        matches!(resp, IpcMessage::Ack { .. }),
        "expected Ack for Shutdown, got {:?}",
        resp
    );

    let received = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("recv timeout")
        .expect("channel closed");
    assert!(matches!(received, IpcMessage::Shutdown));
}

#[tokio::test]
async fn server_responds_ack_to_prompt_reply() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("reply_test.sock");
    let mut server = IpcServer::bind(path.clone()).await.unwrap();
    let mut rx = server.take_rx().expect("rx not taken yet");

    let msg = IpcMessage::PromptReply {
        from: AgentId::new(),
        text: "hello reply".into(),
        outcome: None,
        cut_off: Vec::new(),
    };
    let resp = client::send(&path, &msg).await.unwrap();
    assert!(
        matches!(resp, IpcMessage::Ack { .. }),
        "expected Ack for PromptReply, got {:?}",
        resp
    );

    // Verify the PromptReply is forwarded to the channel
    let received = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("recv timeout")
        .expect("channel closed");
    match received {
        IpcMessage::PromptReply { text, .. } => assert_eq!(text, "hello reply"),
        other => panic!("unexpected message: {:?}", other),
    }
}
