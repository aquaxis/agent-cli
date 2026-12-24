use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::error::{AppError, Result};
use crate::ipc::IpcMessage;

pub async fn send(socket: &Path, msg: &IpcMessage) -> Result<IpcMessage> {
    let stream = tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(socket))
        .await
        .map_err(|_| AppError::ipc("connect timed out"))?
        .map_err(|e| AppError::ipc(format!("connect {} failed: {e}", socket.display())))?;
    let (read_half, mut write_half) = stream.into_split();
    let line = serde_json::to_string(msg)?;
    write_half.write_all(line.as_bytes()).await?;
    write_half.write_all(b"\n").await?;
    write_half.shutdown().await.ok();
    let mut reader = BufReader::new(read_half).lines();
    // The reply line is bounded like the connect is: a peer that accepted and
    // then never writes an Ack (the message was not even parsed) must surface
    // as an error instead of hanging the sender indefinitely — the sender
    // tier (tool/CLI) bounds its own wait well above this.
    if let Some(line) = tokio::time::timeout(Duration::from_secs(10), reader.next_line())
        .await
        .map_err(|_| AppError::ipc("timed out waiting for the peer's reply"))?
        .map_err(|e| AppError::ipc(format!("read {} failed: {e}", socket.display())))?
    {
        let resp: IpcMessage = serde_json::from_str(&line)?;
        Ok(resp)
    } else {
        Err(AppError::ipc("no response from peer"))
    }
}

/// What is known about a message after [`deliver`].
#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    /// The peer acknowledged it.
    Accepted,
    /// The peer does not have it: it was never reached, or it said no.
    Refused(String),
    /// It may or may not have it: something was sent and no clear answer came.
    Unknown(String),
}

/// [`send`] for a sender that must know whether the peer has the message:
/// everything after the connection was made and before an answer came counts as
/// unknown. Each of the two steps, connecting and the exchange, gets `limit`.
pub async fn deliver(socket: &Path, msg: &IpcMessage, limit: Duration) -> Delivery {
    let mut line = match serde_json::to_string(msg) {
        Ok(line) => line,
        Err(e) => return Delivery::Refused(e.to_string()),
    };
    line.push('\n');
    let stream = match tokio::time::timeout(limit, UnixStream::connect(socket)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => return Delivery::Refused(format!("connect failed: {e}")),
        Err(_) => return Delivery::Refused("connect timed out".to_string()),
    };
    let exchange = async {
        let (read_half, mut write_half) = stream.into_split();
        write_half.write_all(line.as_bytes()).await?;
        BufReader::new(read_half).lines().next_line().await
    };
    match tokio::time::timeout(limit, exchange).await {
        Ok(Ok(Some(answer))) => match serde_json::from_str::<IpcMessage>(&answer) {
            Ok(IpcMessage::Ack { .. }) => Delivery::Accepted,
            Ok(IpcMessage::Error { message }) => Delivery::Refused(message),
            _ => Delivery::Unknown(format!("unexpected answer: {answer}")),
        },
        Ok(Ok(None)) => Delivery::Unknown("the connection closed without an answer".to_string()),
        Ok(Err(e)) => Delivery::Unknown(e.to_string()),
        Err(_) => Delivery::Unknown(format!("no answer within {} s", limit.as_secs())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    /// Deliver to a peer that reads the message and then does `answer`.
    async fn deliver_to(answer: Option<&'static str>, hold: bool) -> Delivery {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("p.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            lines.next_line().await.unwrap();
            if let Some(answer) = answer {
                write.write_all(answer.as_bytes()).await.unwrap();
            }
            if hold {
                std::future::pending::<()>().await;
            }
        });
        let got = deliver(&socket, &IpcMessage::Ping, Duration::from_millis(300)).await;
        peer.abort();
        got
    }

    #[tokio::test]
    async fn only_a_clear_answer_settles_a_delivery() {
        assert_eq!(
            deliver_to(Some("{\"kind\":\"ack\",\"id\":0}\n"), true).await,
            Delivery::Accepted
        );
        assert_eq!(
            deliver_to(
                Some("{\"kind\":\"error\",\"message\":\"stopping\"}\n"),
                true
            )
            .await,
            Delivery::Refused("stopping".into())
        );
        for (answer, hold) in [(None, true), (None, false), (Some("what?\n"), true)] {
            assert!(
                matches!(deliver_to(answer, hold).await, Delivery::Unknown(_)),
                "{answer:?} {hold}"
            );
        }
    }

    #[tokio::test]
    async fn an_unreachable_peer_does_not_have_the_message() {
        let dir = tempfile::tempdir().unwrap();
        let got = deliver(
            &dir.path().join("none.sock"),
            &IpcMessage::Ping,
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(got, Delivery::Refused(_)), "{got:?}");
    }
}
