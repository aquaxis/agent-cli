//! OpenCode provider.
//!
//! Supports two modes selected by configuration (see AI_PRJ_DESIGN.md 3.1):
//!
//! * **Cloud (OpenCode Zen)** — when an API key is resolved. Two wire formats
//!   selected by `[provider.opencode] api`: `"openai"` (default) →
//!   `POST {base_url}/chat/completions` (`[DONE]` SSE); `"anthropic"` →
//!   `POST {base_url}/messages` (Anthropic SSE, reuses the Claude parser).
//!   `Authorization: Bearer <key>` either way, plus a stable
//!   `x-opencode-session` (required by the Go endpoints, which otherwise answer
//!   HTTP 400 `MissingSessionID`) and a `User-Agent: agent-cli/<version>`.
//!   Default cloud `base_url` is `https://opencode.ai/zen/v1` (use
//!   `https://opencode.ai/zen/go/v1` for the "go" endpoints).
//! * **Local (`opencode serve`)** — when no API key is resolved. Performs the
//!   native session handshake: `POST /session` then `POST /session/:id/message`
//!   which returns a synchronous JSON body `{ info, parts }`. No auth header.
//!   Default local `base_url` is `http://127.0.0.1:4096`.
//!
//! All wire-protocol specifics are isolated in `to_openai_messages`,
//! `flatten_history`, `handle_opencode_frame` (cloud SSE) and
//! `parse_local_parts` (local sync JSON) so the `Provider` trait and the agent
//! loop are unaffected by either shape.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::ai::claude::{
    default_max_tokens, handle_frame, takes_temperature, to_anthropic_messages, ClaudeParseState,
    ToolLoop,
};
use crate::ai::openai_chat::{self, handle_openai_frame, OpenAiParseState};
use crate::ai::stream::{sse_events, FrameOutcome};
use crate::ai::tool_bridge::{to_anthropic_tools, to_openai_tools};
use crate::ai::{
    http_error, Capabilities, EventStream, Message, Provider, ProviderContext, ProviderEvent,
    ToolSpec,
};
use crate::config::{Config, ConfigSource};
use crate::error::{AppError, Result};

/// Cloud-mode wire format / endpoint (opencode Zen). Selected by
/// `[provider.opencode] api`; ignored in local mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloudApi {
    /// OpenAI-compatible `{base}/chat/completions` (default).
    OpenAi,
    /// Anthropic-compatible `{base}/messages`.
    Anthropic,
}

impl CloudApi {
    fn parse(s: Option<&str>) -> Self {
        match s.map(|x| x.trim().to_ascii_lowercase()).as_deref() {
            Some("anthropic") | Some("messages") => CloudApi::Anthropic,
            _ => CloudApi::OpenAi,
        }
    }

    fn path(self) -> &'static str {
        match self {
            CloudApi::OpenAi => "/chat/completions",
            CloudApi::Anthropic => "/messages",
        }
    }
}

/// A cloud request, fully built and ready to be handed to `reqwest`.
pub(crate) struct CloudRequest {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Value,
}

/// Cloud endpoint URL for `base` under the selected API style.
fn cloud_url(base: &str, api: CloudApi) -> String {
    format!("{}{}", base.trim_end_matches('/'), api.path())
}

/// Cached local-mode session state (opt-in `persistent_session`).
#[derive(Default)]
struct PersistState {
    /// OpenCode server `session_id`, or `None` until first created.
    id: Option<String>,
    /// Count of agent-cli history messages already delivered to the session.
    sent_count: usize,
    /// System prompt the session was created with (reset on change).
    sys: String,
}

pub struct OpenCodeProvider {
    /// `Some` => cloud (Zen) mode; `None` => local `opencode serve` mode.
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
    pub temperature: Option<f32>,
    /// Most output tokens of one answer; sent with `api = "anthropic"` only.
    pub max_tokens: u32,
    /// Opt-in: reuse one server session across turns (local mode only).
    pub persistent_session: bool,
    /// Cloud wire format (OpenAI vs Anthropic compatible). Local mode ignores.
    pub(crate) cloud_api: CloudApi,
    /// Stable conversation id sent as `x-opencode-session` on **cloud**
    /// requests. OpenCode Go rejects a request without it (HTTP 400
    /// `MissingSessionID`); the rest of Zen uses it for routing and
    /// prompt-cache affinity. Unrelated to `PersistState::id`, which is an
    /// OpenCode **server** session created by the local handshake and never
    /// sent to a gateway.
    pub(crate) session_id: String,
    pub client: reqwest::Client,
    pub context: ProviderContext,
    /// Persistent-session bookkeeping. `tokio::sync::Mutex` because it is
    /// held across `.await`; calls are serialized (turns are sequential).
    session: tokio::sync::Mutex<PersistState>,
    /// The answers of the running tool loop (`api = "anthropic"`).
    tool_loop: ToolLoop,
}

impl OpenCodeProvider {
    pub fn from_config(cfg: &Config, source: &ConfigSource) -> Result<Self> {
        let entry = cfg
            .provider
            .opencode
            .as_ref()
            .ok_or_else(|| AppError::provider("opencode", "[provider.opencode] missing"))?;
        // `api_key_env` is NOT defaulted (design 3.1). A missing key simply
        // means local mode; it is only an error if a cloud endpoint rejects
        // the request, surfaced naturally as an HTTP 401 ProviderError.
        let key_env = entry.api_key_env.clone();
        let key_value = key_env.as_ref().and_then(|k| std::env::var(k).ok());
        let context = ProviderContext::new(source, key_env, key_value.as_deref());
        let base_url = entry.base_url.clone().unwrap_or_else(|| {
            if key_value.is_some() {
                "https://opencode.ai/zen/v1".to_string()
            } else {
                "http://127.0.0.1:4096".to_string()
            }
        });
        let model = entry
            .model
            .clone()
            .unwrap_or_else(|| "claude-sonnet-4-5".to_string());
        // One id per provider, i.e. per agent process: stable across the turns
        // of a conversation, distinct between agents. Not reset by `/clear` —
        // it is a routing key, not conversation state, and re-minting it would
        // discard the gateway's prompt cache for no gain.
        let session_id = entry
            .session_id
            .clone()
            .unwrap_or_else(|| format!("ses_{}", ulid::Ulid::new().to_string().to_lowercase()));
        // See ollama.rs — default 900s for streaming reasoning models.
        let client_timeout = entry.request_timeout_secs.unwrap_or(900);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(client_timeout))
            .build()?;
        let max_tokens = entry
            .max_tokens
            .unwrap_or_else(|| default_max_tokens(&model));
        let cloud_api = CloudApi::parse(entry.api.as_deref());
        // The local server is sent no temperature at all.
        let anthropic = cloud_api == CloudApi::Anthropic && key_value.is_some();
        let temperature = entry
            .temperature
            .filter(|_| !anthropic || takes_temperature(&model, false));
        if let Some(t) = entry.temperature.filter(|_| temperature.is_none()) {
            tracing::warn!("[provider.opencode] temperature: {t} is not sent; {model} takes none");
        }
        Ok(Self {
            api_key: key_value,
            base_url,
            model,
            max_tokens,
            temperature,
            persistent_session: entry.persistent_session.unwrap_or(false),
            cloud_api,
            session_id,
            client,
            context,
            session: tokio::sync::Mutex::new(PersistState::default()),
            tool_loop: ToolLoop::default(),
        })
    }

    fn provider_error(
        &self,
        status: reqwest::StatusCode,
        headers: &reqwest::header::HeaderMap,
        text: String,
    ) -> AppError {
        http_error("opencode", status, headers, text, &self.context)
    }

    /// Everything about a cloud request that does not need the network: URL,
    /// headers and JSON body. Extracted from `complete_stream_cloud` so the
    /// wire — in particular `x-opencode-session` — can be asserted by a test
    /// instead of read off the code.
    pub(crate) fn build_cloud_request(
        &self,
        api: CloudApi,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> CloudRequest {
        let mut headers: Vec<(&'static str, String)> =
            vec![("content-type", "application/json".to_string())];
        let body = match api {
            CloudApi::OpenAi => {
                let mut body = json!({
                    "model": self.model,
                    "stream": true,
                    "messages": to_openai_messages(messages),
                });
                if !tools.is_empty() {
                    body["tools"] = Value::Array(to_openai_tools(tools));
                }
                body
            }
            CloudApi::Anthropic => {
                let (system, msgs) = to_anthropic_messages(messages);
                let mut body = json!({
                    "model": self.model,
                    "max_tokens": self.max_tokens,
                    "stream": true,
                    "messages": msgs,
                });
                if let Some(sys) = system {
                    body["system"] = Value::String(sys);
                }
                if !tools.is_empty() {
                    body["tools"] = Value::Array(to_anthropic_tools(tools));
                }
                headers.push(("anthropic-version", "2023-06-01".to_string()));
                body
            }
        };
        let mut body = body;
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(key) = &self.api_key {
            headers.push(("authorization", format!("Bearer {key}")));
            // Native Anthropic auth as well, for gateway compatibility.
            if api == CloudApi::Anthropic {
                headers.push(("x-api-key", key.clone()));
            }
        }
        // Required by OpenCode Go, which answers HTTP 400 `MissingSessionID`
        // without it. Sent on every cloud request rather than only on a URL
        // that looks like a Go endpoint: a Go host behind a proxy would defeat
        // sniffing, and a stable id is what the rest of Zen wants too.
        headers.push(("x-opencode-session", self.session_id.clone()));
        // OpenCode asks clients to identify themselves rather than arrive under
        // an HTTP library's default agent string.
        headers.push((
            "user-agent",
            format!("agent-cli/{}", env!("CARGO_PKG_VERSION")),
        ));
        CloudRequest {
            url: cloud_url(&self.base_url, api),
            headers,
            body,
        }
    }

    /// Cloud (OpenCode Zen) — picks the OpenAI-compatible
    /// (`{base}/chat/completions`, `[DONE]`-terminated SSE) or
    /// Anthropic-compatible (`{base}/messages`, Claude SSE parser) endpoint
    /// per `[provider.opencode] api`. Auth for the Anthropic style is sent as
    /// both `Authorization: Bearer` (Zen convention) and `x-api-key` (native
    /// Anthropic), plus `anthropic-version`, for gateway compatibility.
    async fn complete_stream_cloud(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<EventStream<'_>> {
        let mut request = self.build_cloud_request(self.cloud_api, messages, tools);
        let keeper = (self.cloud_api == CloudApi::Anthropic)
            .then(|| self.tool_loop.restore(&mut request.body));
        let mut req = self.client.post(&request.url).json(&request.body);
        for (name, value) in &request.headers {
            req = req.header(*name, value);
        }
        let resp = ensure_success!(
            req.send().await?,
            "agent_cli::ai::opencode",
            "opencode",
            &self.context
        )?;
        let bytes = resp.bytes_stream();
        Ok(match self.cloud_api {
            CloudApi::OpenAi => {
                let mut state = OpenAiParseState::new("opencode");
                sse_events(bytes, "opencode", &self.model, move |frame| match frame {
                    Some(frame) => handle_opencode_frame(frame, &mut state),
                    None => state.body_ended(),
                })
            }
            CloudApi::Anthropic => {
                let mut state = ClaudeParseState::new("opencode", self.max_tokens, keeper);
                sse_events(bytes, "opencode", &self.model, move |frame| match frame {
                    Some(frame) => handle_frame(frame, &mut state),
                    None => state.body_ended(),
                })
            }
        })
    }

    /// Local (`opencode serve`) — create an ephemeral session then post one
    /// message; the response is synchronous JSON `{ info, parts }`.
    ///
    /// agent-cli replays full history every turn, so the entire conversation
    /// is flattened into a single message into a fresh session (design 3.4
    /// risk mitigation: ephemeral session per turn).
    async fn complete_stream_local(&self, messages: &[Message]) -> Result<EventStream<'_>> {
        let base = self.base_url.trim_end_matches('/');

        // 1. Create a session.
        let resp = self
            .client
            .post(format!("{base}/session"))
            .header("content-type", "application/json")
            .json(&json!({}))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();
            return Err(self.provider_error(status, &headers, text));
        }
        let session: Value = resp.json().await.map_err(|e| {
            AppError::provider("opencode", format!("invalid session response: {e}"))
        })?;
        let session_id = session
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AppError::provider("opencode", "session response missing `id`"))?
            .to_string();

        // 2. Post the flattened conversation as one message.
        let (system, prompt) = flatten_history(messages);
        let mut msg_body = json!({
            "model": self.model,
            "parts": [{ "type": "text", "text": prompt }],
        });
        if let Some(sys) = system {
            msg_body["system"] = Value::String(sys);
        }
        let resp = self
            .client
            .post(format!("{base}/session/{session_id}/message"))
            .header("content-type", "application/json")
            .json(&msg_body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();
            return Err(self.provider_error(status, &headers, text));
        }
        let reply: Value = resp.json().await.map_err(|e| {
            AppError::provider("opencode", format!("invalid message response: {e}"))
        })?;

        let mut events = parse_local_parts(reply.get("parts").unwrap_or(&Value::Null));
        events.push(ProviderEvent::Done);
        Ok(Box::pin(futures::stream::iter(events)))
    }

    /// Create a new local session and return its id.
    async fn create_session(&self, base: &str) -> Result<String> {
        let resp = self
            .client
            .post(format!("{base}/session"))
            .header("content-type", "application/json")
            .json(&json!({}))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();
            return Err(self.provider_error(status, &headers, text));
        }
        let session: Value = resp.json().await.map_err(|e| {
            AppError::provider("opencode", format!("invalid session response: {e}"))
        })?;
        session
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| AppError::provider("opencode", "session response missing `id`"))
    }

    /// Local mode with `persistent_session`: reuse one server session across
    /// turns, sending only new user/tool turns. The server retains prior
    /// context, so the full history is not re-flattened each turn. The session
    /// is recreated when the history is cleared or shrinks or the system prompt
    /// changes; a stale-session HTTP error triggers one transparent retry. A
    /// new session is given the whole conversation.
    async fn complete_stream_local_persistent(
        &self,
        messages: &[Message],
    ) -> Result<EventStream<'_>> {
        let base = self.base_url.trim_end_matches('/').to_string();
        let (system, conversation) = flatten_history(messages);
        let system = system.unwrap_or_default();

        let mut guard = self.session.lock().await;

        // Reset rule: no session, history shrank (cleared), or system changed.
        let needs_new =
            guard.id.is_none() || messages.len() < guard.sent_count || guard.sys != system;
        if needs_new {
            let id = self.create_session(&base).await?;
            *guard = PersistState {
                id: Some(id),
                sent_count: 0,
                sys: system.clone(),
            };
        }

        // An empty session gets the system prompt and all there is of the
        // conversation, one that knows it only what is new.
        let send = |session_id: &str, sent_count: usize| {
            let empty = sent_count == 0;
            let text = if empty {
                conversation.clone()
            } else {
                new_turn_text(messages, sent_count)
            };
            let mut body = json!({
                "model": self.model,
                "parts": [{ "type": "text", "text": text }],
            });
            if empty && !system.is_empty() {
                body["system"] = Value::String(system.clone());
            }
            self.client
                .post(format!("{base}/session/{session_id}/message"))
                .header("content-type", "application/json")
                .json(&body)
                .send()
        };

        let session_id = guard.id.clone().expect("session id set above");
        let mut resp = send(&session_id, guard.sent_count).await?;

        // One transparent retry if the server lost the session.
        if matches!(resp.status().as_u16(), 404 | 400 | 410) {
            let id = self.create_session(&base).await?;
            *guard = PersistState {
                id: Some(id.clone()),
                sent_count: 0,
                sys: system.clone(),
            };
            resp = send(&id, 0).await?;
        }

        if !resp.status().is_success() {
            let status = resp.status();
            let headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();
            return Err(self.provider_error(status, &headers, text));
        }
        let reply: Value = resp.json().await.map_err(|e| {
            AppError::provider("opencode", format!("invalid message response: {e}"))
        })?;

        guard.sent_count = messages.len();
        drop(guard);

        let mut events = parse_local_parts(reply.get("parts").unwrap_or(&Value::Null));
        events.push(ProviderEvent::Done);
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// Concatenate the new `User` / `ToolResult` turns at and after `from` into one
/// labelled text blob. `Assistant` turns are skipped (the server generates and
/// retains its own assistant reply); `System` is handled via the session.
/// Falls back to the most recent `User` message if nothing new qualifies.
fn new_turn_text(messages: &[Message], from: usize) -> String {
    let mut body = String::new();
    for m in messages.iter().skip(from) {
        match m {
            Message::User { content } => {
                body.push_str("User: ");
                body.push_str(content);
                body.push_str("\n\n");
            }
            Message::ToolResult { content, .. } => {
                body.push_str("Tool result: ");
                body.push_str(content);
                body.push_str("\n\n");
            }
            Message::Assistant { .. } | Message::System { .. } => {}
        }
    }
    let trimmed = body.trim_end();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    // Fallback: resend the latest user message so a reply is still produced.
    messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::User { content } => Some(content.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// OpenAI chat-completions message mapping of the cloud mode, with the
/// reasoning echoed back.
fn to_openai_messages(messages: &[Message]) -> Vec<Value> {
    openai_chat::to_openai_messages(messages, true)
}

/// Flatten history for the local session API: system messages are joined into
/// the `system` field; the remaining turns are concatenated into one labelled
/// text prompt (the local endpoint takes a single new message's parts).
pub(crate) fn flatten_history(messages: &[Message]) -> (Option<String>, String) {
    let mut system: Option<String> = None;
    let mut body = String::new();
    for m in messages {
        match m {
            Message::System { content } => match system.as_mut() {
                Some(s) => {
                    s.push('\n');
                    s.push_str(content);
                }
                None => system = Some(content.clone()),
            },
            Message::User { content } => {
                body.push_str("User: ");
                body.push_str(content);
                body.push_str("\n\n");
            }
            // Local session-API path (not the shipped cloud config); tool
            // calls are not represented in this flat text form.
            Message::Assistant { content, .. } => {
                body.push_str("Assistant: ");
                body.push_str(content);
                body.push_str("\n\n");
            }
            Message::ToolResult { content, .. } => {
                body.push_str("Tool result: ");
                body.push_str(content);
                body.push_str("\n\n");
            }
        }
    }
    (system, body.trim_end().to_string())
}

/// Pure parser for one cloud-mode (OpenAI-compatible) chat-completions SSE
/// frame: the shared chat-completions parser with DeepSeek's
/// `delta.reasoning_content` surfaced as `Thinking`.
pub(crate) fn handle_opencode_frame(frame: &str, state: &mut OpenAiParseState) -> FrameOutcome {
    handle_openai_frame(frame, state, true)
}

/// Pure parser for the local session-API synchronous reply's `parts` array.
/// `text` parts become `Text`; `tool` parts become a best-effort `ToolUse`;
/// anything else is skipped.
pub(crate) fn parse_local_parts(parts: &Value) -> Vec<ProviderEvent> {
    let mut events = Vec::new();
    let arr = match parts.as_array() {
        Some(a) => a,
        None => return events,
    };
    for part in arr {
        let ty = part.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match ty {
            "text" => {
                if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                    if !t.is_empty() {
                        events.push(ProviderEvent::Text {
                            delta: t.to_string(),
                        });
                    }
                }
            }
            "tool" => {
                let id = part
                    .get("callID")
                    .or_else(|| part.get("id"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                let name = part
                    .get("tool")
                    .or_else(|| part.get("name"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                let args = part
                    .get("state")
                    .and_then(|s| s.get("input"))
                    .or_else(|| part.get("input"))
                    .cloned()
                    .unwrap_or(Value::Object(Default::default()));
                if !name.is_empty() {
                    events.push(ProviderEvent::ToolUse { id, name, args });
                }
            }
            _ => {}
        }
    }
    events
}

#[async_trait]
impl Provider for OpenCodeProvider {
    fn name(&self) -> &str {
        "opencode"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: true,
            tool_use: true,
            thinking: false,
        }
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn turn_can_move(&self) -> bool {
        // The cloud endpoint is stateless; a local server keeps the session and
        // runs the tools itself.
        self.api_key.is_some()
    }

    fn begin_turn(&self) {
        self.tool_loop.clear();
    }

    async fn reset_conversation(&self) {
        *self.session.lock().await = PersistState::default();
    }

    async fn complete_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<EventStream<'_>> {
        if self.api_key.is_some() {
            self.complete_stream_cloud(messages, tools).await
        } else if self.persistent_session {
            self.complete_stream_local_persistent(messages).await
        } else {
            self.complete_stream_local(messages).await
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ai/opencode.rs"]
mod tests;
