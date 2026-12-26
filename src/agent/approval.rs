//! The question whether a tool may run, and the wait for its answer.

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use super::CancelToken;

/// Tool execution approval request sent to the REPL input loop.
///
/// The `agent` task waits for the user's y/N response via `response` oneshot::Sender.
pub struct ApprovalRequest {
    /// The sub-agent that asks, or `None` for this process's own agent.
    pub asker: Option<String>,
    pub tool_name: String,
    pub args: Value,
    pub response: oneshot::Sender<Verdict>,
}

/// The answer to an [`ApprovalRequest`]. Only `Yes` lets the tool run, and so
/// does no answer at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Yes,
    No,
    /// No, and stop the prompt the call belongs to.
    Cancel,
}

/// Send an approval request to the REPL input loop and wait for a response.
///
/// - `approval_tx` is `None` (tests or no approval handler connected): return `false` for safety.
/// - Send fails (input loop already terminated): `false`.
/// - oneshot receive fails (input loop discarded state): `false`.
///
/// Direct `std::io::stdin().read_line()` is prohibited because it competes with tokio's
/// stdin reader, causing the approval `y` input to be misattributed.
pub(super) async fn request_approval(
    approval_tx: Option<&mpsc::Sender<ApprovalRequest>>,
    tool_name: String,
    args: Value,
    cancel: &CancelToken,
) -> bool {
    let Some(tx) = approval_tx else {
        return false;
    };
    let (resp_tx, resp_rx) = oneshot::channel::<Verdict>();
    let req = ApprovalRequest {
        asker: None,
        tool_name,
        args,
        response: resp_tx,
    };
    if tx.send(req).await.is_err() {
        return false;
    }
    // The wait is cancellable on purpose. A request nobody can answer (the
    // interactive session left unattended mid-turn) otherwise wedges the turn
    // — and, because the agent's input is strictly serial, every input queued
    // behind it never processes at all. On a raised cancellation the call is
    // denied and the turn unwinds through the normal cancelled path, which
    // frees the queue.
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        r = resp_rx => matches!(r, Ok(Verdict::Yes)),
    }
}
