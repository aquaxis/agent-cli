use super::*;
use serde_json::json;
use std::io::Write;
use std::time::Duration;

async fn soon<T>(what: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), what)
        .await
        .expect("in time")
}

fn pair() -> (Link<ToSub, ToMain>, Link<ToMain, ToSub>) {
    let (a, b) = StdUnixStream::pair().unwrap();
    (open(a).unwrap(), open(b).unwrap())
}

#[tokio::test]
async fn every_message_arrives_as_it_was_sent() {
    let (mut main, mut sub) = pair();
    for message in [
        ToSub::Run {
            job: 1,
            text: "two\nlines \u{2028} and \"quotes\"".into(),
        },
        ToSub::Cancel { job: 1 },
        ToSub::Answer {
            request: 7,
            approved: true,
        },
    ] {
        main.tx.send(message.clone()).unwrap();
        assert_eq!(soon(sub.rx.recv()).await, Some(message));
    }
    let done = |outcome| ToMain::Done {
        job: 1,
        outcome,
        text: "t".into(),
    };
    for message in [
        ToMain::Hello {
            protocol: PROTOCOL,
            id: AgentId::new(),
            pid: 42,
            model: "m".into(),
        },
        ToMain::StartFailed {
            message: "no key".into(),
        },
        ToMain::Ask {
            request: 7,
            job: 1,
            tool: "bash".into(),
            args: json!({"command": "ls\n", "n": [1, 2.5, null]}),
        },
        ToMain::CutOff {
            message: "at the limit".into(),
        },
        done(TurnOutcome::Answered),
        done(TurnOutcome::Failed {
            message: "401".into(),
        }),
        done(TurnOutcome::Cancelled),
    ] {
        sub.tx.send(message.clone()).unwrap();
        assert_eq!(soon(main.rx.recv()).await, Some(message));
    }
}

/// Dropping the sender is how an end is closed: what was sent before still
/// arrives, then the other side sees the end, and so does this one.
#[tokio::test]
async fn closing_one_end_ends_both_after_the_last_message() {
    let (main, mut sub) = pair();
    // More than a socket buffer, so the writer cannot be done at once.
    let text = "x".repeat(4 << 20);
    main.tx
        .send(ToSub::Run {
            job: 1,
            text: text.clone(),
        })
        .unwrap();
    let Link { tx, mut rx, writer } = main;
    drop(tx);
    assert_eq!(soon(sub.rx.recv()).await, Some(ToSub::Run { job: 1, text }));
    soon(writer).await.unwrap();
    assert_eq!(soon(sub.rx.recv()).await, None);
    // The sub-agent's side has not let go of its sender.
    soon(sub.writer).await.unwrap();
    assert_eq!(soon(rx.recv()).await, None);
}

#[tokio::test]
async fn an_unreadable_line_closes_the_connection() {
    for line in ["what?\n", "\n", "{\"kind\":\"from_the_future\"}\n"] {
        let (a, mut b) = StdUnixStream::pair().unwrap();
        let mut main: Link<ToSub, ToMain> = open(a).unwrap();
        b.write_all(line.as_bytes()).unwrap();
        assert_eq!(soon(main.rx.recv()).await, None, "{line:?}");
        soon(main.writer).await.unwrap();
        // Closed towards the other side too, although `tx` is still held.
        b.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut rest = Vec::new();
        std::io::Read::read_to_end(&mut b, &mut rest).unwrap();
        assert!(rest.is_empty());
    }
}
