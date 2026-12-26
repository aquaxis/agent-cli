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

    /// An ask whose outcome arrives on `result_rx` — the seam the tests use
    /// to stand in for the socket runner.
    #[cfg(test)]
    pub(crate) fn from_channel(
        label: &str,
        result_rx: tokio::sync::mpsc::Receiver<std::result::Result<String, String>>,
    ) -> Self {
        Self {
            label: label.to_string(),
            result_rx,
        }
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

    /// How many asks this holds, counting an outcome already taken off a
    /// receiver but not yet handed out. Test-only: nothing outside the tests
    /// counts the set — the loop arms its select on `is_empty`.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.asks.len() + usize::from(self.taken.is_some())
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
mod tests {
    use super::*;
    use crate::id::AgentId;
    use crate::ipc::server::IpcServer;
    use crate::ipc::IpcMessage;
    use crate::tools::ToolCtx;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn build_ctx(registry_dir: &Path) -> ToolCtx {
        crate::tools::test_ctx_in(registry_dir.to_path_buf())
    }

    /// Write a registry entry JSON file manually (without RegistryHandle, so it
    /// is not cleaned up by Drop when the setup function returns).
    fn write_registry_entry(dir: &Path, entry: &crate::ipc::registry::RegistryEntry) {
        let meta_path = dir.join(format!("{}.json", entry.id.as_str()));
        let raw = serde_json::to_vec_pretty(entry).unwrap();
        std::fs::write(&meta_path, raw).unwrap();
    }

    #[test]
    fn reply_failure_disambiguates_by_registry() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().to_path_buf();

        // A peer that resolves (socket file present, our own pid): the plain
        // timeout text stands on its own.
        let entry = make_entry(path.clone(), std::process::id());
        write_registry_entry(&path, &entry);
        assert_eq!(
            disambiguate_reply_failure(
                "timed out waiting for reply after 120s",
                &path,
                entry.id.as_str()
            ),
            "timed out waiting for reply after 120s"
        );

        // A peer that does not resolve: the message names the gap.
        assert_eq!(
            disambiguate_reply_failure(
                "reply channel closed without response",
                &path,
                "no-such-peer",
            ),
            "peer no-such-peer stopped before replying (reply channel closed without response)"
        );
        let _ = std::fs::remove_file(&entry.socket);
    }

    fn make_entry(dir: PathBuf, pid: u32) -> crate::ipc::registry::RegistryEntry {
        use crate::ipc::registry::RegistryEntry;
        use chrono::Utc;
        let id = AgentId::new();
        let socket = dir.join(format!("{}.sock", id.as_str()));
        std::fs::write(&socket, b"").unwrap();
        RegistryEntry {
            id,
            name: Some("peer".into()),
            group: None,
            pid,
            started_at: Utc::now(),
            provider: "ollama".into(),
            model: "m".into(),
            socket,
            persona: None,
            ancestors: Vec::new(),
            turn: None,
        }
    }

    /// Create a mock peer: bind an IpcServer, register a registry entry,
    /// spawn a task that receives a Prompt and sends a PromptReply to the
    /// specified reply_to socket.
    async fn setup_mock_peer_with_reply(
        registry_dir: &Path,
        name: &str,
        reply_text: &str,
        outcome: Option<crate::ipc::TurnOutcome>,
        cut_off: Vec<String>,
    ) -> crate::ipc::registry::RegistryEntry {
        use crate::ipc::registry::RegistryEntry;
        use chrono::Utc;

        let id = AgentId::new();
        let socket_path = registry_dir.join(format!("{}.sock", id.as_str()));
        let mut server = IpcServer::bind(socket_path.clone()).await.unwrap();
        let mut rx = server.take_rx().unwrap();

        let reply_text = reply_text.to_string();
        tokio::spawn(async move {
            let _server = server;
            if let Some(IpcMessage::Prompt {
                reply_to: Some(reply_socket),
                ..
            }) = rx.recv().await
            {
                let reply = IpcMessage::PromptReply {
                    from: AgentId::new(),
                    text: reply_text,
                    outcome,
                    cut_off,
                };
                let _ = client::send(&reply_socket, &reply).await;
            }
        });

        let entry = RegistryEntry {
            id: id.clone(),
            name: Some(name.into()),
            group: None,
            pid: std::process::id(),
            started_at: Utc::now(),
            provider: "mock".into(),
            model: "mock".into(),
            socket: socket_path,
            persona: None,
            ancestors: Vec::new(),
            turn: None,
        };
        write_registry_entry(registry_dir, &entry);
        entry
    }

    /// Only an answer is a success: a failed or a cancelled turn comes back as
    /// an error with the text the peer gave.
    #[tokio::test]
    async fn an_ask_whose_turn_did_not_answer_is_an_error() {
        use crate::ipc::TurnOutcome;
        for outcome in [
            TurnOutcome::Failed {
                message: "401".into(),
            },
            TurnOutcome::Cancelled,
        ] {
            let dir = TempDir::new().unwrap();
            let why = outcome.reply_text("");
            setup_mock_peer_with_reply(dir.path(), "broken", &why, Some(outcome), Vec::new()).await;
            let got = ask_peer_once(&AgentId::new(), dir.path(), "broken", "hello").await;
            assert_eq!(got, Err(why));
        }
    }

    #[tokio::test]
    async fn an_ask_names_the_answers_that_were_cut_off_before_the_reply() {
        let dir = TempDir::new().unwrap();
        let notices = vec!["at the limit".to_string()];
        setup_mock_peer_with_reply(dir.path(), "peer", "done", None, notices).await;
        let got = ask_peer_once(&AgentId::new(), dir.path(), "peer", "hello").await;
        assert_eq!(got, Ok("warning: at the limit\nreply:\ndone".to_string()));
    }

    /// Create a mock peer that does NOT send a reply (for fire-and-forget test).
    async fn setup_mock_peer_no_reply(
        registry_dir: &Path,
        name: &str,
    ) -> crate::ipc::registry::RegistryEntry {
        use crate::ipc::registry::RegistryEntry;
        use chrono::Utc;

        let id = AgentId::new();
        let socket_path = registry_dir.join(format!("{}.sock", id.as_str()));
        let mut server = IpcServer::bind(socket_path.clone()).await.unwrap();
        let mut rx = server.take_rx().unwrap();

        tokio::spawn(async move {
            let _server = server;
            let _ = rx.recv().await;
        });

        let entry = RegistryEntry {
            id: id.clone(),
            name: Some(name.into()),
            group: None,
            pid: std::process::id(),
            started_at: Utc::now(),
            provider: "mock".into(),
            model: "mock".into(),
            socket: socket_path,
            persona: None,
            ancestors: Vec::new(),
            turn: None,
        };
        write_registry_entry(registry_dir, &entry);
        entry
    }

    #[test]
    fn the_delivery_is_chosen_by_the_sender_with_the_old_flag_still_working() {
        assert_eq!(Delivery::resolve(None, false).unwrap(), Delivery::Prompt);
        // The deprecated flag keeps its meaning for calls written before
        // `delivery` existed.
        assert_eq!(Delivery::resolve(None, true).unwrap(), Delivery::Ask);
        assert_eq!(
            Delivery::resolve(Some("prompt"), true).unwrap(),
            Delivery::Prompt
        );
        assert_eq!(
            Delivery::resolve(Some("report"), false).unwrap(),
            Delivery::Report
        );
        assert_eq!(
            Delivery::resolve(Some("ask"), false).unwrap(),
            Delivery::Ask
        );
        assert_eq!(
            Delivery::resolve(Some(" report "), false).unwrap(),
            Delivery::Report
        );
        assert_eq!(Delivery::resolve(Some(""), true).unwrap(), Delivery::Ask);
        // Guessing would be wrong: the difference is whether the peer spends a
        // turn, so an unknown value names the three valid ones.
        let err = Delivery::resolve(Some("shout"), false).unwrap_err();
        assert!(err.contains("\"shout\""), "{err}");
        for valid in ["prompt", "report", "ask"] {
            assert!(err.contains(valid), "{err}");
        }
    }

    /// A peer that speaks this version records the report and runs no turn.
    #[tokio::test]
    async fn report_delivery_sends_a_context_message() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (entry, mut rx) = setup_listening_peer(&dir, "worker").await;
        write_registry_entry(&dir, &entry);

        let out = SendToTool
            .invoke(
                json!({"peer": "worker", "text": "the finished result", "delivery": "report"}),
                &build_ctx(&dir),
            )
            .await
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("runs no turn"), "{}", out.content);

        match rx.recv().await.expect("the peer received something") {
            IpcMessage::Context { text, .. } => assert_eq!(text, "the finished result"),
            other => panic!("a report must not arrive as a prompt: {other:?}"),
        }
    }

    #[tokio::test]
    async fn prompt_delivery_still_sends_a_prompt() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (entry, mut rx) = setup_listening_peer(&dir, "worker").await;
        write_registry_entry(&dir, &entry);

        let out = SendToTool
            .invoke(
                json!({"peer": "worker", "text": "do this"}),
                &build_ctx(&dir),
            )
            .await
            .unwrap();
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("as a prompt"), "{}", out.content);
        match rx.recv().await.expect("the peer received something") {
            IpcMessage::Prompt { text, reply_to, .. } => {
                assert_eq!(text, "do this");
                assert!(reply_to.is_none(), "the default is fire-and-forget");
            }
            other => panic!("expected a prompt, got {other:?}"),
        }
    }

    /// An older agent-cli cannot parse the context message and answers with an
    /// error. The text still has to arrive, so it goes as a prompt — and the
    /// result says the peer will answer it rather than only record it.
    #[tokio::test]
    async fn an_older_peer_falls_back_to_a_prompt() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (entry, socket) = registry_entry_for(&dir, "legacy");
        write_registry_entry(&dir, &entry);

        // Stand in for a v0.16.0 peer: answer anything it cannot parse with the
        // same error the real server sends, and accept a prompt.
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_task = seen.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            while let Ok((stream, _)) = listener.accept().await {
                let seen = seen_task.clone();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut lines = BufReader::new(read_half).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let response = if line.contains(r#""kind":"context""#) {
                            seen.lock().unwrap().push("context".into());
                            r#"{"kind":"error","message":"parse error: unknown variant `context`"}"#
                                .to_string()
                        } else {
                            seen.lock().unwrap().push("prompt".into());
                            r#"{"kind":"ack","id":0}"#.to_string()
                        };
                        let _ = write_half.write_all(response.as_bytes()).await;
                        let _ = write_half.write_all(b"\n").await;
                    }
                });
            }
        });

        let out = SendToTool
            .invoke(
                json!({"peer": "legacy", "text": "the result", "delivery": "report"}),
                &build_ctx(&dir),
            )
            .await
            .unwrap();
        assert!(out.ok, "the sender's turn must not fail: {}", out.content);
        assert!(out.content.contains("as a prompt"), "{}", out.content);
        assert!(
            out.content.contains("does not support report delivery"),
            "the model is told the peer will answer instead: {}",
            out.content
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["context".to_string(), "prompt".to_string()],
            "the context was tried first, then the prompt"
        );
    }

    /// A registry entry and its socket path, without a server behind it.
    fn registry_entry_for(
        dir: &std::path::Path,
        name: &str,
    ) -> (crate::ipc::registry::RegistryEntry, PathBuf) {
        use crate::ipc::registry::RegistryEntry;
        use chrono::Utc;
        let id = AgentId::new();
        let socket = dir.join(format!("{}.sock", id.as_str()));
        (
            RegistryEntry {
                id,
                name: Some(name.to_string()),
                group: None,
                pid: std::process::id(),
                started_at: Utc::now(),
                provider: "ollama".into(),
                model: "m".into(),
                socket: socket.clone(),
                persona: None,
                ancestors: Vec::new(),
                turn: None,
            },
            socket,
        )
    }

    /// A peer that accepts messages and hands them to the caller.
    async fn setup_listening_peer(
        dir: &std::path::Path,
        name: &str,
    ) -> (
        crate::ipc::registry::RegistryEntry,
        tokio::sync::mpsc::Receiver<IpcMessage>,
    ) {
        let (entry, socket) = registry_entry_for(dir, name);
        let mut server = IpcServer::bind(socket).await.unwrap();
        let rx = server.take_rx().unwrap();
        // The server lives as long as the test does.
        std::mem::forget(server);
        (entry, rx)
    }

    #[tokio::test]
    async fn peer_ask_runner_returns_the_mock_reply() {
        let dir = TempDir::new().unwrap();
        let registry_dir = dir.path().to_path_buf();
        std::fs::create_dir_all(&registry_dir).unwrap();
        let _entry = setup_mock_peer_with_reply(
            &registry_dir,
            "mock-peer",
            "hello from peer",
            None,
            Vec::new(),
        )
        .await;
        let mut ask = PeerAsk::spawn(
            &AgentId::new(),
            registry_dir,
            "mock-peer".into(),
            "hi".into(),
        );
        let result = tokio::time::timeout(Duration::from_secs(10), ask.next())
            .await
            .expect("the runner answers well within the bound")
            .expect("the runner yields a result");
        assert!(result.is_ok(), "the mock replies, got: {result:?}");
        assert_eq!(result.unwrap(), "hello from peer".to_string());
    }

    #[tokio::test]
    async fn pending_asks_deliver_every_outcome_with_its_peer() {
        // Two asks pending at once: the second must not displace the first
        // (a replaced single slot dropped the earlier receiver and its
        // answer). Both outcomes arrive, in arrival order, each labelled.
        let (tx_a, rx_a) = tokio::sync::mpsc::channel(1);
        let (tx_b, rx_b) = tokio::sync::mpsc::channel(1);
        let mut pending = PendingAsks::default();
        pending.push(PeerAsk::from_channel("kid-a", rx_a));
        pending.push(PeerAsk::from_channel("kid-b", rx_b));
        assert_eq!(pending.len(), 2);

        tx_b.send(Ok("Hi from b".to_string())).await.unwrap();
        tx_a.send(Err("timed out".to_string())).await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), pending.next())
            .await
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(5), pending.next())
            .await
            .unwrap();
        let mut got = vec![first, second];
        got.sort_by(|x, y| x.0.cmp(&y.0));
        assert_eq!(
            got,
            vec![
                ("kid-a".to_string(), Some(Err("timed out".to_string()))),
                ("kid-b".to_string(), Some(Ok("Hi from b".to_string()))),
            ]
        );
        assert!(pending.is_empty());

        // A runner that goes away ends only its own ask.
        let (tx_c, rx_c) = tokio::sync::mpsc::channel(1);
        let (_tx_d, rx_d) = tokio::sync::mpsc::channel(1);
        pending.push(PeerAsk::from_channel("kid-c", rx_c));
        pending.push(PeerAsk::from_channel("kid-d", rx_d));
        drop(tx_c);
        let ended = tokio::time::timeout(Duration::from_secs(5), pending.next())
            .await
            .unwrap();
        assert_eq!(ended, ("kid-c".to_string(), None));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending.asks[0].label(), "kid-d");
    }

    #[tokio::test]
    async fn a_lost_select_race_keeps_the_outcome_for_the_next_call() {
        // `select!` polls every arm and runs the one it picks; the futures
        // of the arms that lost the same poll are dropped. An arm whose
        // future already took an outcome off a receiver must not lose it
        // with the dropped return value: the next call delivers it.
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let mut pending = PendingAsks::default();
        pending.push(PeerAsk::from_channel("kid-a", rx));
        tx.send(Ok("Hi from a".to_string())).await.unwrap();

        // The losing poll: an arm's future is polled, takes the outcome off
        // the receiver, and is then dropped because another arm won. The
        // arm's poll is reproduced by hand so the loss is certain on every
        // run: `select!` returns as soon as an earlier arm is Ready (with
        // `biased;`) and would not poll this arm at all.
        {
            let mut fut = std::pin::pin!(pending.next());
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            // The value is already queued, so a single poll is enough.
            let _ = std::future::Future::poll(fut.as_mut(), &mut cx);
        }
        assert!(
            !pending.is_empty(),
            "the taken outcome still counts as pending"
        );

        let (label, outcome) = tokio::time::timeout(Duration::from_secs(5), pending.next())
            .await
            .unwrap();
        assert_eq!(label, "kid-a");
        assert_eq!(outcome, Some(Ok("Hi from a".to_string())));
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn send_to_wait_reply_returns_response() {
        let dir = TempDir::new().unwrap();
        let registry_dir = dir.path().to_path_buf();
        std::fs::create_dir_all(&registry_dir).unwrap();

        let _entry = setup_mock_peer_with_reply(
            &registry_dir,
            "mock-peer",
            "hello from peer",
            None,
            Vec::new(),
        )
        .await;

        let tool = SendToTool;
        let ctx = build_ctx(&registry_dir);
        let args = json!({
            "peer": "mock-peer",
            "text": "hi",
            "wait_reply": true
        });

        let result = tokio::time::timeout(Duration::from_secs(10), tool.invoke(args, &ctx))
            .await
            .expect("invoke timeout");

        assert!(result.is_ok(), "invoke should succeed");
        let output = result.unwrap();
        assert!(output.ok, "output should be ok, got: {}", output.content);
        assert_eq!(output.content, "hello from peer");
    }

    #[tokio::test]
    async fn send_to_without_wait_reply_is_fire_and_forget() {
        let dir = TempDir::new().unwrap();
        let registry_dir = dir.path().to_path_buf();
        std::fs::create_dir_all(&registry_dir).unwrap();

        let entry = setup_mock_peer_no_reply(&registry_dir, "mock-peer2").await;

        let tool = SendToTool;
        let ctx = build_ctx(&registry_dir);
        let args = json!({
            "peer": "mock-peer2",
            "text": "fire and forget"
        });

        let result = tokio::time::timeout(Duration::from_secs(10), tool.invoke(args, &ctx))
            .await
            .expect("invoke timeout");

        assert!(result.is_ok(), "invoke should succeed");
        let output = result.unwrap();
        assert!(output.ok, "output should be ok, got: {}", output.content);
        assert!(
            output.content.contains(&entry.id.to_string()),
            "output should contain peer id, got: {}",
            output.content
        );
        assert!(
            output.content.starts_with("delivered to"),
            "output should start with 'delivered to', got: {}",
            output.content
        );
    }
}
