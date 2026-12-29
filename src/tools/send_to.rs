use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::Result;
use crate::ipc::server::IpcServer;
use crate::ipc::{client, registry, IpcMessage};
use crate::tools::{Tool, ToolCtx, ToolOutput};

pub struct SendToTool;

#[derive(Debug, Deserialize)]
struct SendArgs {
    peer: String,
    text: String,
    /// `"prompt"` (default) | `"report"` | `"ask"`. See [`Delivery`].
    #[serde(default)]
    delivery: Option<String>,
    /// Deprecated alias: `true` means `delivery = "ask"`. Kept so calls and
    /// personas written before `delivery` existed keep working.
    #[serde(default)]
    wait_reply: bool,
}

/// How a message is delivered — and, more to the point, what it costs the peer.
///
/// Only the sender knows whether it is asking something or handing over a
/// result, so the sender chooses: a report that arrives as a prompt makes the
/// peer run a turn and compose an answer nobody will read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// A prompt the peer answers in its own session; nothing comes back here.
    Prompt,
    /// A result added to the peer's conversation without running a turn.
    Report,
    /// A prompt whose answer is waited for and returned as the tool output.
    Ask,
}

impl Delivery {
    /// `delivery` wins when given; otherwise the deprecated `wait_reply` flag;
    /// otherwise a plain prompt, which is what this tool has always done.
    pub(crate) fn resolve(
        delivery: Option<&str>,
        wait_reply: bool,
    ) -> std::result::Result<Self, String> {
        match delivery.map(str::trim) {
            None | Some("") => Ok(if wait_reply {
                Delivery::Ask
            } else {
                Delivery::Prompt
            }),
            Some("prompt") => Ok(Delivery::Prompt),
            Some("report") => Ok(Delivery::Report),
            Some("ask") => Ok(Delivery::Ask),
            Some(other) => Err(format!(
                "unknown delivery {other:?}: use \"prompt\" (the peer answers in its own \
                 session), \"report\" (added to the peer's conversation without costing it a \
                 turn) or \"ask\" (wait for the peer's answer)"
            )),
        }
    }
}

#[async_trait]
impl Tool for SendToTool {
    fn name(&self) -> &str {
        "send_to"
    }

    fn description(&self) -> &str {
        "Send a message to another agent (peer) running locally, by agent-id or display name. Choose how it is delivered: delivery=\"prompt\" (default) has the peer answer it in its own session; delivery=\"report\" adds it to the peer's conversation without making it run a turn, which is how a child hands a finished result back to the agent that created it; delivery=\"ask\" waits for the peer's answer and returns it here."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "peer": {"type": "string"},
                "text": {"type": "string"},
                "delivery": {
                    "type": "string",
                    "enum": ["prompt", "report", "ask"],
                    "default": "prompt",
                    "description": "prompt = the peer answers it in its own session (nothing returns here); report = added to the peer's conversation without costing it a turn, for handing over a finished result; ask = wait for the peer's answer and return it here."
                },
                "wait_reply": {
                    "type": "boolean",
                    "default": false,
                    "description": "Deprecated alias for delivery=\"ask\"."
                }
            },
            "required": ["peer", "text"]
        })
    }

    async fn invoke(&self, args: Value, ctx: &ToolCtx) -> Result<ToolOutput> {
        let parsed: SendArgs = serde_json::from_value(args)?;
        let delivery = match Delivery::resolve(parsed.delivery.as_deref(), parsed.wait_reply) {
            Ok(d) => d,
            Err(why) => return Ok(ToolOutput::err(why)),
        };
        let peer = match registry::resolve_peer(&ctx.registry_dir, &parsed.peer) {
            Ok(p) => p,
            Err(e) => return Ok(ToolOutput::err(e.to_string())),
        };

        if delivery == Delivery::Report {
            return match deliver_report(&ctx.self_id, &ctx.registry_dir, &parsed.peer, &parsed.text)
                .await
            {
                Ok(text) => Ok(ToolOutput::ok(text)),
                Err(message) => Ok(ToolOutput::err(message)),
            };
        }

        if delivery == Delivery::Prompt {
            // Fire-and-forget (existing behavior)
            let msg = IpcMessage::Prompt {
                from: ctx.self_id.clone(),
                from_name: None,
                text: parsed.text.clone(),
                reply_to: None,
            };
            match client::send(&peer.socket, &msg).await {
                Ok(IpcMessage::Ack { .. }) => Ok(ToolOutput::ok(format!(
                    "delivered to {} as a prompt (it answers in its own session)",
                    peer.id.as_str()
                ))),
                Ok(IpcMessage::Error { message }) => Ok(ToolOutput::err(message)),
                Ok(other) => Ok(ToolOutput::err(format!("unexpected response: {:?}", other))),
                Err(e) => Ok(ToolOutput::err(e.to_string())),
            }
        } else {
            let mut ask = PeerAsk::spawn(
                &ctx.self_id,
                ctx.registry_dir.clone(),
                parsed.peer.clone(),
                parsed.text.clone(),
            );
            match ask.next().await {
                Some(Ok(text)) => Ok(ToolOutput::ok(text)),
                Some(Err(why)) => Ok(ToolOutput::err(why)),
                None => Ok(ToolOutput::err("the ask runner went away before an answer")),
            }
        }
    }
}

/// A timeout or a closed reply channel on ask-mode means "no answer", but not
/// *why*: the peer may simply be slow, or it may have been stopped and never
/// processed the prompt. On the failure paths the registry now resolves the
/// real question — a peer that is gone says so.
pub(crate) fn disambiguate_reply_failure(why: &str, registry_dir: &Path, peer: &str) -> String {
    match registry::resolve_peer(registry_dir, peer) {
        // still registered: the timeout stands on its own
        Ok(_) => why.to_string(),
        Err(_) => format!("peer {peer} stopped before replying ({why})"),
    }
}

/// Send `text` to `peer` as a report and return the confirmation the caller
/// can print as-is. The REPL's `/send` command and this tool share the
/// behaviour: the report is a [`IpcMessage::Context`], and when the peer
/// cannot parse that variant (an agent-cli that predates report delivery) the
/// text still has to arrive, so it is re-sent as an ordinary prompt and the
/// outcome says so — the caller's next step differs (the peer will run a turn
/// and answer in its own session instead of only recording the text).
pub(crate) async fn deliver_report(
    from_id: &crate::id::AgentId,
    registry_dir: &Path,
    peer_name: &str,
    text: &str,
) -> std::result::Result<String, String> {
    let peer = registry::resolve_peer(registry_dir, peer_name).map_err(|e| e.to_string())?;
    let msg = IpcMessage::Context {
        from: from_id.clone(),
        from_name: None,
        text: text.to_string(),
    };
    match client::send(&peer.socket, &msg).await {
        Ok(IpcMessage::Ack { .. }) => Ok(format!(
            "reported to {} (added to its conversation; it runs no turn and sends no answer)",
            peer.id.as_str()
        )),
        Ok(IpcMessage::Error { message }) => {
            let fallback = IpcMessage::Prompt {
                from: from_id.clone(),
                from_name: None,
                text: text.to_string(),
                reply_to: None,
            };
            match client::send(&peer.socket, &fallback).await {
                Ok(IpcMessage::Ack { .. }) => Ok(format!(
                    "delivered to {} as a prompt: that agent does not support report \
                     delivery, so it will answer this in its own session instead of only \
                     recording it (it said: {message})",
                    peer.id.as_str()
                )),
                Ok(IpcMessage::Error { message }) => Err(message),
                Ok(other) => Err(format!("unexpected response: {other:?}")),
                Err(e) => Err(e.to_string()),
            }
        }
        Ok(other) => Err(format!("unexpected response: {other:?}")),
        Err(e) => Err(e.to_string()),
    }
}

/// A peer prompt sent in ask mode, waited for on its own task.
///
/// The REPL's `/send` command shares this runner with the tool's ask
/// delivery: the socket dance, the 120 s bound and the registry-backed
/// disambiguation of a failed wait live here once. The task is spawned at
/// the call site and its result arrives on the channel, so an interactive
/// caller can keep its own loop alive while the answer is on its way.
pub(crate) struct PeerAsk {
    /// The peer as the caller named it, so an outcome that arrives next to
    /// other pending asks can say whose it is.
    label: String,
    result_rx: tokio::sync::mpsc::Receiver<std::result::Result<String, String>>,
}

impl std::fmt::Debug for PeerAsk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerAsk")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

impl PeerAsk {
    /// Resolve the peer, bind a one-shot reply socket, send the prompt and
    /// wait up to both the documented 120 s and the peer's own patience on a
    /// background task. The first value off the channel is the whole outcome.
    pub(crate) fn spawn(
        from_id: &crate::id::AgentId,
        registry_dir: PathBuf,
        peer_name: String,
        text: String,
    ) -> Self {
        let (result_tx, result_rx) = tokio::sync::mpsc::channel(1);
        let from_id = from_id.clone();
        let label = peer_name.clone();
        tokio::spawn(async move {
            let result = ask_peer_once(&from_id, &registry_dir, &peer_name, &text).await;
            // The receiver is held by the caller's `next()` until it has the
            // answer; if the caller went away the channel is closed and the
            // result simply has nowhere to go — the ask is over either way.
            let _ = result_tx.send(result).await;
        });
        Self { label, result_rx }
    }

    /// The peer as the caller named it.
    pub(crate) fn label(&self) -> &str {
        &self.label
    }

    /// The ask's outcome: the peer's answer on success, the (disambiguated)
    /// failure text on error, or nothing at all when the caller went away
    /// before the background task finished.
    pub(crate) async fn next(&mut self) -> Option<std::result::Result<String, String>> {
        self.result_rx.recv().await
    }
}

/// Every `/send --ask` still waiting for its peer. An interactive loop holds
/// one of these and polls [`PendingAsks::next`] in a single select arm, so a
/// second ask never displaces the first: each outcome is yielded as it
/// arrives, together with the label of the peer it came from.
#[derive(Debug, Default)]
pub(crate) struct PendingAsks {
    asks: Vec<PeerAsk>,
    /// An outcome already taken off a receiver, waiting for the caller's
    /// next poll. Set when a poll wins a value and cleared as soon as it is
    /// handed out, so a future dropped by a `select!` race cannot lose it.
    taken: Option<(String, Option<std::result::Result<String, String>>)>,
}

impl PendingAsks {
    pub(crate) fn push(&mut self, ask: PeerAsk) {
        self.asks.push(ask);
    }

    /// Nothing left to wait for: no ask still pending and no outcome already
    /// taken off a receiver but not yet handed out.
    pub(crate) fn is_empty(&self) -> bool {
        self.asks.is_empty() && self.taken.is_none()
    }

    /// The next outcome of any pending ask, with its peer's label. The ask
    /// that produced it is finished (its runner sends one value at most) and
    /// leaves the set; `None` in the pair means that ask's runner went away
    /// with nothing to say. With nothing pending this never resolves.
    ///
    /// Cancel-safe: a poll that takes an outcome off a receiver stores it
    /// here first, so dropping the future in a lost `select!` race (another
    /// arm won the same poll) leaves the outcome waiting for the next call
    /// instead of losing it with the dropped return value.
    pub(crate) async fn next(&mut self) -> (String, Option<std::result::Result<String, String>>) {
        std::future::poll_fn(|cx| {
            // An outcome already taken off a receiver on an earlier poll is
            // delivered here first, and leaves; this is the only place a
            // taken outcome leaves, so it is delivered exactly once.
            if let Some(taken) = self.taken.take() {
                return std::task::Poll::Ready(taken);
            }
            for i in 0..self.asks.len() {
                if let std::task::Poll::Ready(outcome) = self.asks[i].result_rx.poll_recv(cx) {
                    let ask = self.asks.remove(i);
                    self.taken = Some((ask.label, outcome));
                    // Return Pending here, not Ready: the caller may be a
                    // `select!` that picks another arm on this very poll and
                    // drops this future, taking a Ready return value with it.
                    // The outcome stays in `taken` and is delivered by the
                    // branch above on the next poll, which the wake-up
                    // below asks for at once.
                    cx.waker().wake_by_ref();
                    return std::task::Poll::Pending;
                }
            }
            std::task::Poll::Pending
        })
        .await
    }
}

async fn ask_peer_once(
    from_id: &crate::id::AgentId,
    registry_dir: &Path,
    peer_name: &str,
    text: &str,
) -> std::result::Result<String, String> {
    let peer = registry::resolve_peer(registry_dir, peer_name).map_err(|e| e.to_string())?;
    let reply_dir = tempfile::tempdir().map_err(|e| format!("temp dir: {e}"))?;
    let reply_socket = reply_dir.path().join("reply.sock");
    let mut reply_server = IpcServer::bind(reply_socket.clone())
        .await
        .map_err(|e| format!("bind reply socket: {e}"))?;
    let mut reply_rx = reply_server.take_rx().expect("rx available after bind");

    let msg = IpcMessage::Prompt {
        from: from_id.clone(),
        from_name: None,
        text: text.to_string(),
        reply_to: Some(reply_socket.clone()),
    };
    match client::send(&peer.socket, &msg).await {
        Ok(IpcMessage::Ack { .. }) => {}
        Ok(IpcMessage::Error { message }) => return Err(message),
        Ok(other) => return Err(format!("unexpected response: {other:?}")),
        Err(e) => return Err(e.to_string()),
    }

    let result = tokio::time::timeout(Duration::from_secs(120), reply_rx.recv()).await;

    drop(reply_server);

    match result {
        Ok(Some(IpcMessage::PromptReply {
            text,
            outcome,
            cut_off,
            ..
        })) => crate::ipc::reply_result(crate::ipc::with_notices(&cut_off, text), outcome),
        Ok(Some(other)) => Err(format!("unexpected reply: {other:?}")),
        Err(_) | Ok(None) => {
            let why = match result {
                Err(_) => "timed out waiting for reply after 120s",
                Ok(None) => "reply channel closed without response",
                _ => unreachable!(),
            };
            Err(disambiguate_reply_failure(why, registry_dir, peer_name))
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tools/send_to.rs"]
mod tests;
