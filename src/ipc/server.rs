use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::mpsc;

use crate::error::{AppError, Result};
use crate::ipc::IpcMessage;

pub struct IpcServer {
    pub socket_path: PathBuf,
    pub rx: Option<mpsc::Receiver<IpcMessage>>,
    /// Raised by the owner once a shutdown begins: while it is set, new
    /// `Prompt` / `Context` messages are answered with an error naming the
    /// state instead of being acked into a queue that would be destroyed.
    stopping: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl IpcServer {
    pub async fn bind(socket_path: PathBuf) -> Result<Self> {
        Self::bind_with(socket_path, None).await
    }

    /// [`bind`](Self::bind) for an agent that takes its work from elsewhere:
    /// every `Prompt` and `Context` is answered with `refusal` and dropped.
    /// Everything else works as usual, so the agent can be pinged and stopped.
    pub async fn bind_refusing(socket_path: PathBuf, refusal: String) -> Result<Self> {
        Self::bind_with(socket_path, Some(refusal.into())).await
    }

    async fn bind_with(socket_path: PathBuf, refusal: Option<Arc<str>>) -> Result<Self> {
        if let Some(parent) = socket_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        // Clean up stale existing socket
        if socket_path.exists() {
            let _ = tokio::fs::remove_file(&socket_path).await;
        }
        let listener = UnixListener::bind(&socket_path)
            .map_err(|e| AppError::ipc(format!("bind {} failed: {e}", socket_path.display())))?;
        // Set permissions to 0600
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(&socket_path, perms)?;

        let (tx, rx) = mpsc::channel::<IpcMessage>(64);
        let stopping = Arc::new(AtomicBool::new(false));
        let stopping_for_handle = Arc::clone(&stopping);

        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let tx = tx.clone();
                        let stopping = Arc::clone(&stopping);
                        let refusal = refusal.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_conn(stream, tx, stopping, refusal).await {
                                tracing::warn!(error = %e, "ipc conn error");
                            }
                        });
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "ipc accept failed");
                        break;
                    }
                }
            }
        });

        Ok(Self {
            socket_path,
            rx: Some(rx),
            stopping: stopping_for_handle,
            task,
        })
    }

    /// A handle to the stopping flag shared with the accept loop. Raise it to
    /// make the server reject new `Prompt` / `Context` messages instead of
    /// acking them into a queue the owner may have stopped reading.
    pub fn stopping(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stopping)
    }

    /// Take ownership of the receive channel. Can only be called once, immediately after `bind`.
    pub fn take_rx(&mut self) -> Option<mpsc::Receiver<IpcMessage>> {
        self.rx.take()
    }

    /// Delete the socket file. Also done automatically by `Drop`, but available for explicit cleanup.
    pub fn cleanup(path: &Path) {
        let _ = std::fs::remove_file(path);
    }
}

impl Drop for IpcServer {
    /// Stop the accept loop and delete the Unix socket file. As a guarantee
    /// of clean app termination, ensures the socket file is removed
    /// regardless of how `run` completes (normal exit or panic).
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

async fn handle_conn(
    stream: tokio::net::UnixStream,
    tx: mpsc::Sender<IpcMessage>,
    stopping: Arc<AtomicBool>,
    refusal: Option<Arc<str>>,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half).lines();
    while let Some(line) = reader.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<IpcMessage>(&line) {
            Ok(msg) => {
                // While the owner is stopping, do not ack Prompt / Context
                // messages into a queue that would be destroyed unread; answer
                // them so the sender learns the agent is going away.
                let refused =
                    if !matches!(msg, IpcMessage::Prompt { .. } | IpcMessage::Context { .. }) {
                        None
                    } else if stopping.load(Ordering::SeqCst) {
                        Some("agent is stopping; message not accepted")
                    } else {
                        refusal.as_deref()
                    };
                if let Some(message) = refused {
                    let err = IpcMessage::Error {
                        message: message.to_string(),
                    };
                    let line = serde_json::to_string(&err)?;
                    write_half.write_all(line.as_bytes()).await?;
                    write_half.write_all(b"\n").await?;
                    continue;
                }
                let response = match &msg {
                    IpcMessage::Prompt { .. }
                    | IpcMessage::PromptReply { .. }
                    | IpcMessage::Context { .. }
                    | IpcMessage::Shutdown => Some(IpcMessage::Ack { id: 0 }),
                    IpcMessage::Ping => Some(IpcMessage::Pong),
                    _ => None,
                };
                if tx.send(msg).await.is_err() {
                    return Ok(());
                }
                if let Some(resp) = response {
                    let line = serde_json::to_string(&resp)?;
                    write_half.write_all(line.as_bytes()).await?;
                    write_half.write_all(b"\n").await?;
                }
            }
            Err(e) => {
                let err = IpcMessage::Error {
                    message: format!("parse error: {e}"),
                };
                let line = serde_json::to_string(&err)?;
                let _ = write_half.write_all(line.as_bytes()).await;
                let _ = write_half.write_all(b"\n").await;
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/ipc/server.rs"]
mod tests;
