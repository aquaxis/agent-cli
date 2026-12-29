use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::id::AgentId;

pub mod client;
pub mod link;
pub mod registry;
pub mod server;

/// JSON Lines message used for inter-process communication.
///
/// Sent and received as one message per line over Unix domain sockets.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcMessage {
    /// Prompt sent to another agent.
    Prompt {
        /// Sender AgentId.
        from: AgentId,
        /// Sender display name (optional).
        from_name: Option<String>,
        /// Message body.
        text: String,
        /// Optional reply socket path. When set, the receiving agent sends a
        /// `PromptReply` to this socket after processing the prompt.
        #[serde(default)]
        reply_to: Option<PathBuf>,
    },
    /// Reply carrying the assistant's response text back to the sender.
    PromptReply {
        /// Sender AgentId (the responding agent).
        from: AgentId,
        /// Assistant response text. When the turn did not end with an answer
        /// it says so itself, for a receiver that does not know `outcome`.
        text: String,
        /// How the turn ended. Absent from an agent older than the field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<TurnOutcome>,
        /// Notices about answers that were cut off while the turn went on.
        /// Not in `text`; an agent older than the field sends none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        cut_off: Vec<String>,
    },
    /// Acknowledgment of successful receipt.
    Ack {
        /// Message identifier (reserved for future use, currently always 0).
        id: u64,
    },
    /// Error response.
    Error {
        /// Human-readable error message.
        message: String,
    },
    /// Connectivity check (request).
    Ping,
    /// Connectivity check (response).
    Pong,
    /// Text to add to the receiving agent's conversation **without starting a
    /// turn**: a result a peer is reporting, which expects no answer. The
    /// receiver appends it and goes on waiting, so a fan-out of children
    /// reporting back costs the parent no provider calls.
    ///
    /// Field names match `Prompt`'s, so the two read alike on the wire and in
    /// the history they produce.
    Context {
        /// Sender AgentId.
        from: AgentId,
        /// Sender display name (optional).
        from_name: Option<String>,
        /// Message body.
        text: String,
    },
    /// Request the receiving agent to shut down gracefully. The receiver Acks
    /// this and then converges on its normal shutdown/cleanup sequence. Used to
    /// stop a headless (detached `serve`) agent that has no controlling TTY.
    Shutdown,
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum TurnOutcome {
    /// The model finished its answer; the text of it may still be empty.
    Answered,
    /// The provider failed, or the turn hit its iteration limit.
    Failed {
        message: String,
    },
    Cancelled,
}

impl TurnOutcome {
    /// The text of a `PromptReply`: a failure or a cancellation is named in it,
    /// because an older receiver sees nothing but this text.
    pub fn reply_text(&self, answer: &str) -> String {
        let what = match self {
            TurnOutcome::Answered if answer.is_empty() => return "(no text response)".to_string(),
            TurnOutcome::Answered => return answer.to_string(),
            TurnOutcome::Failed { message } => format!("the turn failed: {message}"),
            TurnOutcome::Cancelled => "turn was cancelled; no answer was produced".to_string(),
        };
        if answer.is_empty() {
            what
        } else {
            format!("{what}\npartial answer:\n{answer}")
        }
    }
}

/// What an asker makes of a `PromptReply`: only an answer is a success. A reply
/// without an outcome comes from an older agent and is taken as an answer.
pub fn reply_result(
    text: String,
    outcome: Option<TurnOutcome>,
) -> std::result::Result<String, String> {
    match outcome {
        None | Some(TurnOutcome::Answered) => Ok(text),
        Some(TurnOutcome::Failed { .. } | TurnOutcome::Cancelled) => Err(text),
    }
}

/// A reply for a reader that gets a single text: the notices stand before it.
pub fn with_notices(cut_off: &[String], text: String) -> String {
    if cut_off.is_empty() {
        return text;
    }
    let notices: String = cut_off.iter().map(|n| format!("warning: {n}\n")).collect();
    format!("{notices}reply:\n{text}")
}

#[cfg(test)]
#[path = "../../tests/unit/ipc.rs"]
mod tests;
