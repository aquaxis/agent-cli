//! The private connection between the main agent and one of its sub-agents:
//! what the two say to each other, and how it travels.
//!
//! It is a socket pair, one end of which the sub-agent is started with as its
//! stdin, and not a pair of messages on the registry sockets: those accept any
//! process of the same user, while here only the two ends can cancel a prompt
//! or answer an approval. Each side also sees the end of the other one, however
//! that came about.

use std::os::unix::net::UnixStream as StdUnixStream;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::id::AgentId;
use crate::ipc::TurnOutcome;

/// Raised with every change an end of another version would misunderstand.
pub const PROTOCOL: u32 = 2;

/// From the main agent to its sub-agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToSub {
    /// A prompt. One at a time; the next only after `Done`.
    Run { job: u64, text: String },
    /// Stop working on `job`. Ignored if that is not the current one.
    Cancel { job: u64 },
    /// The answer to the `Ask` with the same number.
    Answer { request: u64, approved: bool },
}

/// From the sub-agent to the main agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToMain {
    /// The first message, sent once the sub-agent is registered.
    Hello {
        protocol: u32,
        id: AgentId,
        pid: u32,
        model: String,
    },
    /// Instead of `Hello`: the start failed and the process ends.
    StartFailed { message: String },
    /// A tool call that no deny rule of the sub-agent refused.
    Ask {
        request: u64,
        job: u64,
        tool: String,
        args: Value,
    },
    /// An answer was cut off, and the job goes on with the calls in it.
    CutOff { message: String },
    /// The last message of a job. `text` is what the model wrote, whatever the
    /// outcome.
    Done {
        job: u64,
        outcome: TurnOutcome,
        text: String,
    },
}

/// One end of the connection. It is closed by dropping every `tx`; `rx` ends
/// when the other side is gone or has sent something unreadable.
pub struct Link<Out, In> {
    pub tx: mpsc::UnboundedSender<Out>,
    pub rx: mpsc::UnboundedReceiver<In>,
    /// Ends when everything sent has been written and every `tx` is dropped,
    /// or when the connection is lost. For a process that is about to exit.
    pub writer: JoinHandle<()>,
}

/// Take over `stream` as one end. Reading and writing have a task each, so a
/// full socket holds up neither the sender nor what comes the other way.
pub fn open<Out, In>(stream: StdUnixStream) -> std::io::Result<Link<Out, In>>
where
    Out: Serialize + Send + 'static,
    In: DeserializeOwned + Send + 'static,
{
    stream.set_nonblocking(true)?;
    let (read_half, write_half) = UnixStream::from_std(stream)?.into_split();
    let (tx, out_rx) = mpsc::unbounded_channel();
    let (in_tx, rx) = mpsc::unbounded_channel();
    // Dropped with the reader task. The connection is lost as a whole: a writer
    // left over would keep the socket open and the other side waiting.
    let (reading, lost) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _reading = reading;
        read_messages(read_half, in_tx).await;
    });
    let writer = tokio::spawn(async move {
        tokio::select! {
            _ = lost => {}
            _ = write_messages(write_half, out_rx) => {}
        }
    });
    Ok(Link { tx, rx, writer })
}

async fn read_messages<In: DeserializeOwned>(
    read_half: OwnedReadHalf,
    in_tx: mpsc::UnboundedSender<In>,
) {
    let mut lines = BufReader::new(read_half).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        match serde_json::from_str(&line) {
            // Nobody listening is no reason to stop: the end of the other side
            // still has to be seen, or the writer would not learn of it.
            Ok(message) => drop(in_tx.send(message)),
            Err(e) => {
                tracing::warn!(error = %e, "unreadable message on a sub-agent link; closing it");
                return;
            }
        }
    }
}

async fn write_messages<Out: Serialize>(
    mut write_half: OwnedWriteHalf,
    mut out_rx: mpsc::UnboundedReceiver<Out>,
) {
    while let Some(message) = out_rx.recv().await {
        let Ok(mut line) = serde_json::to_string(&message) else {
            return;
        };
        line.push('\n');
        if write_half.write_all(line.as_bytes()).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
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
}
