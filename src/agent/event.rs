//! What goes into the agent task and what comes out of it.

use std::path::PathBuf;

use serde_json::Value;

use crate::id::AgentId;

#[derive(Debug, Clone)]
pub enum AgentInput {
    UserPrompt(String),
    /// A prompt from the main agent this one works for. It is the user's own as
    /// far as the turn goes; its end is reported as `Done` over the link.
    Assigned {
        job: u64,
        text: String,
    },
    PeerPrompt {
        from: AgentId,
        from_name: Option<String>,
        text: String,
        reply_to: Option<PathBuf>,
    },
    SetSystemPrompt(String),
    /// Initialize conversation history (keep only system prompt, remove all User/Assistant/ToolResult).
    /// Issued from the REPL command `/clear`.
    ClearHistory,
    Cancel,
    /// Text to add to the conversation **without running a turn**: the result
    /// of a `!` command the user ran in their own terminal. The agent appends
    /// it and goes back to waiting — no provider request, no events — so the
    /// next question carries it.
    Context {
        text: String,
        /// What produced the text. A peer's report does not wait for the end of
        /// the turn: it goes in before the next request.
        source: ContextSource,
    },
}

/// Where an [`AgentInput::Context`] message came from.
#[derive(Debug, Clone)]
pub enum ContextSource {
    /// A `!<command>` run at the REPL prompt.
    Shell { command: String, status: String },
    /// A result another agent reported with the context delivery of `send_to`.
    /// Unlike a peer *prompt*, it costs this agent no turn.
    Peer {
        from: AgentId,
        from_name: Option<String>,
    },
}

/// The text a reported result is appended as: the same header shape a peer
/// prompt already carries, so a model reading its own history sees the two
/// alike and can tell which child reported what.
pub fn peer_context_text(from: &AgentId, from_name: Option<&str>, text: &str) -> String {
    let header = match from_name {
        Some(n) => format!("[peer report from {} ({})]", n, from.as_str()),
        None => format!("[peer report from {}]", from.as_str()),
    };
    format!("{header}\n{text}")
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// Start of a turn, emitted exactly once before any other event of that
    /// turn. It prints nothing; it is the boundary the REPL's progress
    /// indicator starts its spinner and elapsed-time count from.
    TurnStart,
    /// The next turn answers another agent's prompt, not a line typed here.
    /// Emitted right before that turn's `TurnStart`; it prints nothing. The
    /// REPL waits for the end of the turn it submitted, so it has to tell the
    /// two apart.
    PeerTurn,
    Thinking {
        text: String,
    },
    Text {
        delta: String,
    },
    ToolCall {
        name: String,
        args: Value,
    },
    ToolResult {
        name: String,
        ok: bool,
        output: String,
    },
    /// End of a turn: the last event of every turn, emitted exactly once,
    /// after a failure and after a cancellation too.
    Done,
    /// Something went wrong during the turn. Never the end of it: the turn's
    /// `Done` follows, and a stream may report more than one error before it.
    Error {
        message: String,
    },
    Info {
        message: String,
    },
    /// An answer was cut off, but the turn goes on with the calls in it.
    /// Without any the turn ends, and this is an `Error`.
    CutOff {
        message: String,
    },
}
