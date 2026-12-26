use std::sync::Arc;

use chrono::Utc;
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::error::Result;
use crate::id::AgentId;

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LogEvent<'a> {
    User {
        text: &'a str,
    },
    Assistant {
        text: &'a str,
    },
    Thinking {
        text: &'a str,
    },
    ToolCall {
        name: &'a str,
        args: &'a serde_json::Value,
    },
    ToolResult {
        name: &'a str,
        ok: bool,
        output: &'a str,
    },
    PeerPrompt {
        from: &'a str,
        text: &'a str,
    },
    System {
        message: &'a str,
    },
    /// A result another agent reported with the context delivery: added to the
    /// conversation without a turn.
    PeerContext {
        from: &'a str,
        text: &'a str,
    },
    /// A shell command the user ran at the prompt with `!`, and the text that
    /// was handed to the model because of it.
    Shell {
        command: &'a str,
        status: &'a str,
        output: &'a str,
    },
    /// A failed turn or failed provider stream. Recorded so failures leave a
    /// trace in the log even when the session display is not being watched.
    Error {
        message: &'a str,
    },
}

pub struct ConversationLog {
    file: Arc<Mutex<tokio::fs::File>>,
}

impl ConversationLog {
    pub async fn open(log_dir: &std::path::Path, id: &AgentId) -> Result<Self> {
        let dir = log_dir.join(id.as_str());
        tokio::fs::create_dir_all(&dir).await?;
        let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let path = dir.join(format!("{stamp}.jsonl"));
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await?;
        Ok(Self {
            file: Arc::new(Mutex::new(file)),
        })
    }

    pub async fn write(&self, event: LogEvent<'_>) -> Result<()> {
        #[derive(Serialize)]
        struct Wrapped<'a> {
            ts: String,
            #[serde(flatten)]
            event: LogEvent<'a>,
        }
        let mut line = serde_json::to_string(&Wrapped {
            ts: Utc::now().to_rfc3339(),
            event,
        })?;
        line.push('\n');
        let mut f = self.file.lock().await;
        f.write_all(line.as_bytes()).await?;
        // `write_all` only hands the bytes to another thread, whose work is lost
        // when the process ends first.
        f.flush().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_entry_is_in_the_file_when_the_write_is_done() {
        let dir = tempfile::tempdir().unwrap();
        let id = AgentId::new();
        let log = ConversationLog::open(dir.path(), &id).await.unwrap();
        let folder = dir.path().join(id.as_str());
        let file = std::fs::read_dir(folder).unwrap().next().unwrap().unwrap();
        for n in 1..=300 {
            log.write(LogEvent::User { text: "x" }).await.unwrap();
            let text = std::fs::read_to_string(file.path()).unwrap();
            assert!(text.ends_with('\n'), "entry {n} is not complete");
            assert_eq!(text.lines().count(), n);
        }
    }
}
