use std::fmt;
use std::path::PathBuf;
use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::config::{Config, ConfigSource};
use crate::error::{AppError, Result};

/// Pass a successful response through; otherwise read the rejected
/// response's status, headers and body, log them at debug level under the
/// calling module's `target`, and evaluate to the provider's diagnostic error
/// (`http_error`). Evaluates to `Result<reqwest::Response>`. A macro rather
/// than a function because `tracing` needs the target as a literal.
macro_rules! ensure_success {
    ($resp:expr, $target:literal, $provider:expr, $context:expr) => {{
        let resp: reqwest::Response = $resp;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            let status = resp.status();
            let headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();
            tracing::debug!(target: $target, status = %status, body = %text, "provider HTTP error");
            Err($crate::ai::http_error(
                $provider, status, &headers, text, $context,
            ))
        }
    }};
}

pub mod claude;
pub mod claude_code;
pub(crate) mod cli_child;
pub mod codex;
pub mod codex_code;
pub mod configured;
mod hosted;
pub mod ollama;
pub(crate) mod openai_chat;
pub mod opencode;
mod pairing;
pub mod stream;
pub mod tool_bridge;
#[cfg(test)]
mod wire_tests;

/// Capabilities provided by the backend.
///
/// REPL and `selftest` use this information for warnings or alternative display of unsupported features.
#[derive(Debug, Clone, Copy, Default)]
pub struct Capabilities {
    /// Whether streaming responses are supported.
    pub streaming: bool,
    /// Whether `tool_use` / function calling can be natively triggered.
    pub tool_use: bool,
    /// Whether thinking blocks (introspection steps) can be received on a separate stream.
    pub thinking: bool,
}

/// A single tool invocation the assistant made in a turn. Recorded on the
/// `Assistant` message so the conversation history can serialize it in the form
/// of each wire — without it, a following `tool` result message has no
/// qualifying predecessor and OpenAI-shaped providers (e.g. DeepSeek via
/// opencode) reject the request with HTTP 400.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw arguments as the model produced them; stringified at
    /// OpenAI serialization time (the API wants `function.arguments` as a
    /// JSON string).
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant {
        content: String,
        /// Tool calls the assistant issued in this turn (empty for a plain
        /// text reply). `#[serde(default)]` keeps already-persisted history
        /// (compaction summaries, logs) loadable; `skip_serializing_if`
        /// keeps the wire shape byte-identical for tool-less messages.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        /// Chain-of-thought the model produced this turn. DeepSeek thinking
        /// mode (via opencode) streams it as `delta.reasoning_content` and
        /// **requires it echoed back** on the prior assistant message in the
        /// next request — omitting it triggers HTTP 400 "The
        /// `reasoning_content` in the thinking mode must be passed back to
        /// the API." `#[serde(default)]` keeps already-persisted history
        /// loadable; `skip_serializing_if` keeps the wire shape unchanged
        /// when there is no reasoning.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
    },
    /// Tool execution result injected synchronously from outside
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: serde_json::Value,
}

/// What a backend gets back for a [`ProviderEvent::HostedCall`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedResult {
    /// The tool's output, or why the call was refused.
    pub content: String,
    pub is_error: bool,
}

/// Not `Clone`: a `HostedCall` carries the only sender of its answer.
#[derive(Debug)]
pub enum ProviderEvent {
    Thinking {
        text: String,
    },
    Text {
        delta: String,
    },
    ToolUse {
        id: String,
        name: String,
        args: serde_json::Value,
    },
    /// A call of a complete answer whose arguments are not JSON; `error` says
    /// why. It is answered with an error, so that the model can repair it.
    UnreadableCall {
        id: String,
        name: String,
        error: String,
    },
    /// The backend's own agent loop asks for a tool of agent-cli and goes on
    /// with the same turn once it has the result. Unlike `ToolUse` it does not
    /// end the answer: the stream stays open.
    ///
    /// What a backend can rely on, and what it has to do:
    /// - `args` is the JSON object the tool's schema describes (`null` counts
    ///   as `{}`). `name` is the tool's name in agent-cli, not the one the
    ///   vendor's program uses.
    /// - Keep the receiver of `reply` and yield the event. The agent loop
    ///   applies the rules, asks the user if need be, runs the tool and sends
    ///   exactly one [`HostedResult`]. A refusal, an unknown tool and a tool
    ///   error arrive as a result with `is_error`.
    /// - A receiver that ends without a result means **not run**, or given up
    ///   halfway because the turn is over: the consumer ignores such events
    ///   (compaction, selftest) or has stopped reading. Answer the vendor's
    ///   program with an error and do not ask again.
    /// - The stream is polled all the time, also while the user is being asked
    ///   and while the tool runs. Go on yielding what arrives, and wait for the
    ///   receiver next to it, never instead of it. More calls may be yielded
    ///   meanwhile; they run one at a time in the order they arrived.
    /// - Time limits are the backend's: a call is open from the moment it is
    ///   yielded until its receiver resolves, either way. The clock of the turn
    ///   has to stand still as long as at least one receiver is unresolved.
    /// - Drop the receiver to withdraw a call: its question is closed, its tool
    ///   abandoned, and a call still waiting for its turn is not started.
    /// - Yielding `Done`, or ending the stream, gives up every open call.
    ///
    /// A backend that emits this must leave [`Provider::turn_can_move`] false.
    HostedCall {
        name: String,
        args: serde_json::Value,
        reply: oneshot::Sender<HostedResult>,
    },
    /// The answer ended at a limit and is not complete; `message` says so to
    /// the user. The calls yielded are complete, one cut in half is not among
    /// them.
    CutOff {
        message: String,
    },
    /// The answer is complete. A stream that ends without it broke off.
    Done,
    Error {
        message: String,
    },
}

pub type EventStream<'a> = Pin<Box<dyn Stream<Item = ProviderEvent> + Send + 'a>>;

/// AI backend abstraction. Each backend returns a `ProviderEvent` stream
/// via `complete_stream`, allowing the upper Agent conversation loop to
/// drive dialog and tool calls without knowing backend-specific representations.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Backend identifier. `"claude"` / `"codex"` / `"ollama"` / `"opencode"` /
    /// `"llama.cpp"`, or the name of a section below `[provider]` for a
    /// provider configured there.
    fn name(&self) -> &str;
    /// Capabilities provided by this backend.
    fn capabilities(&self) -> Capabilities;
    /// Currently used model name.
    fn model(&self) -> &str;
    /// Whether a request can be dropped halfway and sent again: true when each
    /// request carries the whole conversation and the tools run here. A backend that runs its own agent
    /// loop or keeps the conversation in a session of its own holds work this
    /// process cannot see, which is why the answer is no unless a backend says
    /// otherwise.
    fn turn_can_move(&self) -> bool {
        false
    }
    /// Forget the conversation the backend holds of its own; the next request
    /// starts a new one. Called when the history is cleared. Nothing to do for
    /// a backend whose requests carry the whole conversation.
    async fn reset_conversation(&self) {}
    /// A new prompt is about to be answered. The requests until the next call
    /// belong to one turn, also when user messages arrive in between.
    fn begin_turn(&self) {}
    /// Return a streaming `ProviderEvent` from the given conversation history and tool definitions.
    async fn complete_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<EventStream<'_>>;

    /// How the HTTP client names itself in its own debug output, so a test can
    /// ask what timeout a constructed provider would ask with. The debug of a
    /// backend of its own is enough; backends that build no HTTP client of
    /// their own say nothing. (Read from the tests alone.)
    #[cfg_attr(not(test), allow(dead_code))]
    fn client_debug(&self) -> String {
        String::new()
    }
}

pub fn build(cfg: &mut Config, source: &ConfigSource) -> Result<Box<dyn Provider>> {
    cfg.apply_opencode_go_defaults();
    cfg.apply_codex_wire_defaults();
    let kind = cfg.provider.kind.as_str();
    // A provider of the user's own and each of the four kinds, whose defaults
    // `Config::resolve_kind` lays over what the section leaves unset, is asked
    // first: its section alone decides, and it is built under its name.
    if let Some(crate::config::ResolvedKind::Configured(provider)) = cfg.resolve_kind(kind) {
        return configured::build(&provider, source);
    }
    match cfg.resolve_kind(kind) {
        // The kinds that keep the construction they have always had. `codex`
        // holds no defaults to fill in: `CodexProvider::from_config` serves it
        // alone.
        Some(crate::config::ResolvedKind::Known("claude")) => {
            Ok(Box::new(claude::ClaudeProvider::from_config(cfg, source)?))
        }
        Some(crate::config::ResolvedKind::Known("claude-cli")) => Ok(Box::new(
            claude_code::ClaudeCodeProvider::from_config(cfg, source)?,
        )),
        Some(crate::config::ResolvedKind::Known("codex")) => {
            Ok(Box::new(codex::CodexProvider::from_config(cfg, source)?))
        }
        Some(crate::config::ResolvedKind::Known("codex-cli")) => Ok(Box::new(
            codex_code::CodexCodeProvider::from_config(cfg, source)?,
        )),
        Some(crate::config::ResolvedKind::Known("ollama")) => {
            Ok(Box::new(ollama::OllamaProvider::from_config(cfg, source)?))
        }
        Some(crate::config::ResolvedKind::Known("opencode")) => Ok(Box::new(
            opencode::OpenCodeProvider::from_config(cfg, source)?,
        )),
        // A kind on the table whose section names the other wire:
        // `resolve_kind` fell back to its name, and `try_resolve_kind` tells
        // the refusal by the section, the word and the wire of the kind.
        Some(crate::config::ResolvedKind::Known(name))
            if crate::config::builtin_defaults(name).is_some() =>
        {
            Err(cfg.try_resolve_kind(name).unwrap_err())
        }
        // Nothing in the configuration answers for the name — no kind, no
        // section. `try_resolve_kind` knows its reasons: a section that could
        // not be read (told by its error) and today's error, which names the
        // missing section.
        _ => match cfg.try_resolve_kind(kind)? {
            crate::config::ResolvedKind::Configured(provider) => {
                configured::build(&provider, source)
            }
            crate::config::ResolvedKind::Known(name) => Err(AppError::provider(
                name,
                format!("unknown provider kind: {name}"),
            )),
        },
    }
}

pub const SUPPORTED: &[&str] = &[
    "claude",
    "claude-cli",
    "codex",
    "codex-cli",
    "ollama",
    "opencode",
    "opencode-go",
    "strata",
    "maya",
    "coralbricks",
    "llama.cpp",
];

/// System messages joined with `\n` into one prompt; `None` when there are
/// none (or all are empty).
pub(crate) fn join_system(messages: &[Message]) -> Option<String> {
    let mut out = String::new();
    for m in messages {
        if let Message::System { content } = m {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(content);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// User messages at and after index `sent`, joined with a blank line.
/// Assistant and tool-result entries are skipped: the CLI backends that use
/// this (`claude-cli`, `codex-cli`) keep their own session holding them, the
/// calls they had agent-cli run (`ProviderEvent::HostedCall`) included.
pub(crate) fn join_user_since(messages: &[Message], sent: usize) -> String {
    let mut out = String::new();
    for m in messages.iter().skip(sent) {
        if let Message::User { content } = m {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(content);
        }
    }
    out
}

/// Message for a provider stream that failed mid-body, carrying the
/// provider/model context the bare reqwest error text lacks. The raw error is
/// kept verbatim at the end so the original text (e.g. reqwest's
/// "error decoding response body") stays grep-able.
pub(crate) fn stream_mid_body(provider: &str, model: &str, raw: &str) -> String {
    format!("provider stream ended mid-body (provider {provider}, model {model}): {raw}")
}

/// The event for a call whose arguments came as text. None at all means that it
/// is called without arguments.
pub(crate) fn tool_use(id: String, name: String, arguments: &str) -> ProviderEvent {
    if arguments.trim().is_empty() {
        let args = serde_json::json!({});
        return ProviderEvent::ToolUse { id, name, args };
    }
    match serde_json::from_str(arguments) {
        Ok(args) => ProviderEvent::ToolUse { id, name, args },
        Err(e) => ProviderEvent::UnreadableCall {
            id,
            name,
            error: e.to_string(),
        },
    }
}

/// The error a service reports in a stream, if this event holds one. Some
/// services send the field, empty, with every event.
pub(crate) fn stream_error(kind: &str, event: &serde_json::Value) -> Option<ProviderEvent> {
    use serde_json::Value;
    let error = event.get("error")?;
    let empty = match error {
        Value::Null | Value::Bool(false) => true,
        Value::String(text) => text.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    };
    if empty {
        return None;
    }
    let message = error["message"].as_str().or(error.as_str());
    let message = message.map_or_else(|| error.to_string(), str::to_string);
    Some(ProviderEvent::Error {
        message: format!("[provider.{kind}] error: {message}"),
    })
}

/// The error for a stream that ended before it said that the answer is complete.
/// Its calls may be incomplete, and after an error the agent runs none.
pub(crate) fn ended_early(kind: &str, calls: &[&str]) -> ProviderEvent {
    ProviderEvent::Error {
        message: format!(
            "[provider.{kind}] the stream ended before the answer was complete; not run: {}",
            calls.join(", ")
        ),
    }
}

/// The notice for an answer a service ended with the reason `length`: at its
/// output limit, or because the context window was full. It does not say which.
pub(crate) fn length_notice(kind: &str) -> String {
    format!(
        "[provider.{kind}] length: the answer was cut off at the output limit \
         or the end of the context window"
    )
}

/// Build the diagnostic error for a response the provider rejected.
///
/// Every provider assembles the same chain from the same three facts (status,
/// headers, body) plus its own context, so the chain lives here once: the
/// request id is recovered from headers or body, the status and body are
/// attached, the provider's config/key context is folded in, and the
/// pattern-specific hint is derived.
pub(crate) fn http_error(
    provider: &str,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    text: String,
    context: &ProviderContext,
) -> AppError {
    let request_id = extract_request_id(headers, &text);
    ProviderError::new(provider)
        .with_http(
            status.as_u16(),
            status.canonical_reason().unwrap_or("").to_string(),
        )
        .with_body(text)
        .with_request_id(request_id)
        .with_context(context)
        .detect_hint()
        .into_app_error()
}

/// Diagnostic information for provider HTTP errors.
///
/// When a 4xx/5xx response is received, this formats all context known to the
/// provider (resolved config file path, `api_key_env` name, masked API key,
/// `request_id`, and pattern-specific hints) for user-friendly display.
#[derive(Debug, Clone)]
pub struct ProviderError {
    pub provider: String,
    pub status: Option<u16>,
    pub status_text: Option<String>,
    pub body: String,
    pub request_id: Option<String>,
    pub config_path: Option<PathBuf>,
    pub api_key_env: Option<String>,
    pub api_key_mask: Option<String>,
    pub hint: Option<String>,
}

impl ProviderError {
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            status: None,
            status_text: None,
            body: String::new(),
            request_id: None,
            config_path: None,
            api_key_env: None,
            api_key_mask: None,
            hint: None,
        }
    }

    pub fn with_http(mut self, status: u16, status_text: impl Into<String>) -> Self {
        self.status = Some(status);
        self.status_text = Some(status_text.into());
        self
    }

    pub fn with_body(mut self, body: impl Into<String>) -> Self {
        self.body = body.into();
        self
    }

    pub fn with_request_id(mut self, request_id: Option<String>) -> Self {
        self.request_id = request_id;
        self
    }

    pub fn with_context(mut self, ctx: &ProviderContext) -> Self {
        self.config_path = Some(ctx.config_path.clone());
        self.api_key_env = ctx.api_key_env.clone();
        self.api_key_mask = ctx.api_key_mask.clone();
        self
    }

    /// Analyze the response pattern and embed a hint message.
    pub fn detect_hint(mut self) -> Self {
        self.hint = derive_hint(self.status, &self.body);
        self
    }

    /// Return as a multi-line summary string for use as the `AppError::provider(...)` payload.
    pub fn into_app_error(self) -> AppError {
        let provider = self.provider.clone();
        AppError::provider(provider, self.to_string())
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Line 1: HTTP status summary
        match (self.status, &self.status_text) {
            (Some(code), Some(text)) => writeln!(f, "HTTP {code} {text}")?,
            (Some(code), None) => writeln!(f, "HTTP {code}")?,
            (None, Some(text)) => writeln!(f, "{text}")?,
            (None, None) => {}
        }
        if let Some(rid) = &self.request_id {
            writeln!(f, "  request_id : {rid}")?;
        }
        if let Some(p) = &self.config_path {
            writeln!(f, "  config     : {}", p.display())?;
        }
        match (&self.api_key_env, &self.api_key_mask) {
            (Some(env), Some(mask)) if !mask.is_empty() => {
                writeln!(f, "  api_key_env: {env} ({mask})")?
            }
            (Some(env), _) => writeln!(f, "  api_key_env: {env} (not set)")?,
            _ => {}
        }
        if !self.body.is_empty() {
            // Body can be very long, so collapse to 1 line and truncate at 1KB
            let one_line = self.body.replace('\n', " ");
            let trimmed: String = one_line.chars().take(1024).collect();
            writeln!(f, "  detail     : {trimmed}")?;
        }
        if let Some(hint) = &self.hint {
            writeln!(f, "  hint       : {hint}")?;
        }
        Ok(())
    }
}

/// Per-provider diagnostic context (resolved config file path, `api_key_env`, and key mask).
#[derive(Debug, Clone)]
pub struct ProviderContext {
    pub config_path: PathBuf,
    pub api_key_env: Option<String>,
    pub api_key_mask: Option<String>,
}

impl ProviderContext {
    pub fn new(
        source: &ConfigSource,
        api_key_env: Option<String>,
        api_key_value: Option<&str>,
    ) -> Self {
        let api_key_mask = api_key_value.map(crate::config::mask_api_key);
        Self {
            config_path: source.path(),
            api_key_env,
            api_key_mask,
        }
    }
}

/// Return a "specific pattern -> remediation hint" mapping based on HTTP status and response body.
pub fn derive_hint(status: Option<u16>, body: &str) -> Option<String> {
    let lower = body.to_lowercase();
    if lower.contains("credit balance is too low") {
        return Some(
            "Your Anthropic account credit balance is too low. \
             Check or purchase credits at https://console.anthropic.com/settings/billing, \
             or set a different account's API key in the environment variable pointed to by `api_key_env`."
                .to_string(),
        );
    }
    // Before the 429 rule: it comes with that status, but waiting does not help.
    if lower.contains("insufficient_credits") {
        return Some(
            "The credit of your account with the provider is used up. \
             Waiting does not help: add credit in the provider's console, \
             or set the key of another account in the environment variable pointed to by `api_key_env`."
                .to_string(),
        );
    }
    // Before the 401 rule: OpenCode Go rejects a request without a stable
    // session id, and a model it does not serve comes back as 401 — neither is
    // a key problem, and the key rule below would claim it is.
    if lower.contains("missingsessionid") || lower.contains("x-opencode-session") {
        return Some(
            "The OpenCode endpoint requires a stable session id header \
             (`x-opencode-session`), which older agent-cli builds did not send. \
             Upgrade agent-cli, or pin one with `[provider.opencode] session_id`."
                .to_string(),
        );
    }
    if lower.contains("model") && lower.contains("is not supported") {
        return Some(
            "The endpoint does not serve this model. List the ids it does serve \
             with `GET {base_url}/models` and set `model` to one of them. \
             (OpenCode Go serves open-weight models only; `claude-*` is on \
             https://opencode.ai/zen/v1, not .../zen/go/v1.)"
                .to_string(),
        );
    }
    if status == Some(401)
        || lower.contains("invalid_api_key")
        || lower.contains("authentication_error")
        || lower.contains("invalid x-api-key")
    {
        return Some(
            "The API key is invalid or has been revoked. \
             Verify the value of the environment variable pointed to by `api_key_env`, \
             or reissue the key from the provider's console."
                .to_string(),
        );
    }
    if status == Some(429) || lower.contains("rate_limit") || lower.contains("rate limit") {
        return Some(
            "Rate limit reached. Wait a few minutes before retrying, \
             or switch to lower-frequency calls."
                .to_string(),
        );
    }
    if matches!(status, Some(s) if (500..600).contains(&s)) {
        return Some(
            "A temporary provider-side outage is suspected. \
             Wait a while before retrying."
                .to_string(),
        );
    }
    None
}

/// Extract `request_id` from response headers or body JSON.
///
/// - Headers: `request-id` / `x-request-id` take priority (case-insensitive).
/// - Body JSON: tries top-level `request_id`, then `error.request_id`, then `id` in order.
pub fn extract_request_id(headers: &reqwest::header::HeaderMap, body: &str) -> Option<String> {
    for name in ["request-id", "x-request-id"] {
        if let Some(v) = headers.get(name) {
            if let Ok(s) = v.to_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        for path in [
            &["request_id"][..],
            &["error", "request_id"][..],
            &["id"][..],
        ] {
            let mut cur = &value;
            let mut ok = true;
            for key in path {
                match cur.get(*key) {
                    Some(v) => cur = v,
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                if let Some(s) = cur.as_str() {
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod diagnostics_tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue};

    #[test]
    fn stream_mid_body_keeps_the_raw_error_verbatim() {
        let m = stream_mid_body(
            "ollama",
            "glm-5.3-flash:cloud",
            "error decoding response body",
        );
        assert!(
            m.starts_with(
                "provider stream ended mid-body (provider ollama, model glm-5.3-flash:cloud): "
            ),
            "context prefix missing: {m}"
        );
        assert!(
            m.ends_with(": error decoding response body"),
            "raw error not kept verbatim: {m}"
        );
    }

    #[test]
    fn hint_for_credit_balance_too_low() {
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}"#;
        let hint = derive_hint(Some(400), body).expect("hint");
        assert!(hint.contains("credit balance"));
        assert!(hint.contains("billing"));
    }

    #[test]
    fn hint_for_authentication_error() {
        let body = r#"{"error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
        let hint = derive_hint(Some(401), body).expect("hint");
        assert!(hint.contains("API key"));
    }

    #[test]
    fn hint_for_missing_opencode_session() {
        // The real body OpenCode Go returns when `x-opencode-session` is absent.
        let body = r#"{"type":"error","error":{"type":"MissingSessionID","message":"Error from provider (Console Go): Request is missing x-opencode-session and cannot be routed efficiently."}}"#;
        let hint = derive_hint(Some(400), body).expect("hint");
        assert!(hint.contains("x-opencode-session"));
        assert!(hint.contains("session_id"));
    }

    #[test]
    fn hint_for_unsupported_model_does_not_blame_the_api_key() {
        // OpenCode Go returns this with HTTP 401, which would otherwise hit the
        // key rule and send the user off to reissue a perfectly good key.
        let body = r#"{"type":"error","error":{"type":"ModelError","message":"Model claude-sonnet-4-5 is not supported"}}"#;
        let hint = derive_hint(Some(401), body).expect("hint");
        assert!(
            hint.contains("/models"),
            "hint should point at the catalogue: {hint}"
        );
        assert!(
            !hint.contains("revoked"),
            "a model error must not be reported as a key problem: {hint}"
        );
    }

    #[test]
    fn hint_for_rate_limit() {
        let hint = derive_hint(Some(429), "rate_limit_exceeded").expect("hint");
        assert!(hint.contains("Rate limit"));
    }

    #[test]
    fn hint_for_used_up_credit_does_not_say_to_wait() {
        let body = r#"{"error":{"code":"insufficient_credits","message":"rate limit"}}"#;
        let hint = derive_hint(Some(429), body).expect("hint");
        assert!(hint.contains("credit"), "{hint}");
        assert!(!hint.contains("Rate limit"), "{hint}");
        for code in ["rate_limit_exceeded", "concurrency_limit"] {
            let body = format!(r#"{{"error":{{"code":"{code}"}}}}"#);
            let hint = derive_hint(Some(429), &body).expect("hint");
            assert!(hint.contains("Rate limit"), "{code}: {hint}");
        }
    }

    #[test]
    fn hint_for_server_error() {
        let hint = derive_hint(Some(503), "service unavailable").expect("hint");
        assert!(hint.contains("temporary"));
    }

    #[test]
    fn hint_none_for_unknown_400() {
        // A 400 that matches neither "credit balance too low" nor "authentication error" yields no hint.
        assert!(derive_hint(Some(400), "something else").is_none());
    }

    #[test]
    fn extract_request_id_from_header() {
        let mut h = HeaderMap::new();
        h.insert("request-id", HeaderValue::from_static("req_abc123"));
        let rid = extract_request_id(&h, "{}").expect("rid");
        assert_eq!(rid, "req_abc123");
    }

    #[test]
    fn extract_request_id_from_x_header_when_no_request_id() {
        let mut h = HeaderMap::new();
        h.insert("x-request-id", HeaderValue::from_static("x_xyz_999"));
        let rid = extract_request_id(&h, "{}").expect("rid");
        assert_eq!(rid, "x_xyz_999");
    }

    #[test]
    fn extract_request_id_from_body_when_no_header() {
        let h = HeaderMap::new();
        let body = r#"{"type":"error","error":{},"request_id":"req_011Caej"}"#;
        let rid = extract_request_id(&h, body).expect("rid");
        assert_eq!(rid, "req_011Caej");
    }

    #[test]
    fn extract_request_id_returns_none_when_missing() {
        let h = HeaderMap::new();
        assert!(extract_request_id(&h, "not-json").is_none());
        assert!(extract_request_id(&h, "{}").is_none());
    }

    #[test]
    fn provider_error_display_contains_all_fields() {
        let pe = ProviderError::new("claude")
            .with_http(400, "Bad Request")
            .with_body(r#"{"error":{"message":"Your credit balance is too low to access the Anthropic API."}}"#)
            .with_request_id(Some("req_abc".to_string()))
            .with_context(&ProviderContext {
                config_path: PathBuf::from("/home/u/.config/agent-cli/config.toml"),
                api_key_env: Some("ANTHROPIC_API_KEY".to_string()),
                api_key_mask: Some("sk-a...nQAA".to_string()),
            })
            .detect_hint();
        let s = pe.to_string();
        assert!(s.contains("HTTP 400"));
        assert!(s.contains("req_abc"));
        assert!(s.contains("/home/u/.config/agent-cli/config.toml"));
        assert!(s.contains("ANTHROPIC_API_KEY"));
        assert!(s.contains("sk-a...nQAA"));
        assert!(s.contains("credit balance"));
        // Prevent credential leakage: unmasked key value must not be included
        assert!(!s.contains("sk-ant-fullkey"));
    }

    #[test]
    fn provider_error_display_marks_unset_key() {
        let pe = ProviderError::new("claude")
            .with_http(401, "Unauthorized")
            .with_context(&ProviderContext {
                config_path: PathBuf::from("/c/agent-cli/config.toml"),
                api_key_env: Some("ANTHROPIC_API_KEY".to_string()),
                api_key_mask: None,
            });
        let s = pe.to_string();
        assert!(s.contains("ANTHROPIC_API_KEY (not set)"));
    }
}

#[cfg(test)]
pub mod testing {
    //! Test helper: `MockProvider` that returns scripted `ProviderEvent` sequences.
    use std::sync::Mutex;

    use super::*;

    pub struct MockProvider {
        pub model: String,
        scripts: Mutex<Vec<Vec<ProviderEvent>>>,
    }

    impl MockProvider {
        /// `scripts[i]` is the event sequence emitted on the i-th `complete_stream` call.
        pub fn new(scripts: Vec<Vec<ProviderEvent>>) -> Self {
            Self {
                model: "mock".into(),
                scripts: Mutex::new(scripts),
            }
        }
    }

    #[async_trait]
    impl Provider for MockProvider {
        fn name(&self) -> &str {
            "mock"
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
            true
        }

        async fn complete_stream(
            &self,
            _messages: &[Message],
            _tools: &[ToolSpec],
        ) -> Result<EventStream<'_>> {
            let mut guard = self.scripts.lock().unwrap();
            let events = if guard.is_empty() {
                vec![ProviderEvent::Done]
            } else {
                guard.remove(0)
            };
            let stream = futures::stream::iter(events);
            Ok(Box::pin(stream))
        }
    }
}
