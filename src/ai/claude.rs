use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::ai::pairing::{as_object, paired};
use crate::ai::stream::{sse_events, FrameOutcome};
use crate::ai::tool_bridge::to_anthropic_tools;
use crate::ai::{
    ended_early, tool_use, Capabilities, EventStream, Message, Provider, ProviderContext,
    ProviderError, ProviderEvent, ToolSpec,
};
use crate::config::{api_key_from_env, Config, ConfigSource, ProviderEntry};
use crate::error::{AppError, Result};

mod tool_loop;

use tool_loop::Keeper;
pub(crate) use tool_loop::ToolLoop;

pub struct ClaudeProvider {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub thinking: bool,
    /// Opt-in Anthropic prompt caching (`cache_control` breakpoints).
    pub prompt_cache: bool,
    pub temperature: Option<f32>,
    /// Most output tokens of one answer, thinking included.
    pub max_tokens: u32,
    pub client: reqwest::Client,
    pub context: ProviderContext,
    /// The answers of the running tool loop, with their thinking.
    tool_loop: ToolLoop,
    /// The configured kind this provider serves. `"claude"` with its section, a
    /// provider configured in a section of the user's own with its name, which
    /// is known to this process only as a name, hence the `String`.
    kind_label: String,
}

impl ClaudeProvider {
    pub fn from_config(cfg: &Config, source: &ConfigSource) -> Result<Self> {
        let entry = cfg
            .provider
            .claude
            .as_ref()
            .ok_or_else(|| AppError::provider("claude", "[provider.claude] missing"))?;
        Self::from_parts_with_source("claude".to_string(), entry.clone(), source)
    }

    /// Build the provider from a whole section under a name. This is the one
    /// constructor with the rule of the wire; `from_config` only decides which
    /// section and which name the selected kind answers for. A configured
    /// provider of the user's own arrives here with its section, the name it
    /// goes by, and the configuration file named in the diagnostics.
    pub(crate) fn from_parts_with_source(
        label: String,
        entry: ProviderEntry,
        source: &ConfigSource,
    ) -> Result<Self> {
        let key_env = entry
            .api_key_env
            .clone()
            .unwrap_or_else(|| "ANTHROPIC_API_KEY".to_string());
        let api_key_raw = api_key_from_env(&label, &key_env);
        let context = ProviderContext::new(source, Some(key_env.clone()), api_key_raw.as_deref());
        let api_key = api_key_raw.ok_or_else(|| {
            ProviderError::new(label.to_string())
                .with_body(format!("env var {key_env} not set"))
                .with_context(&context)
                .into_app_error()
        })?;
        let base_url = entry
            .base_url
            .clone()
            .unwrap_or_else(|| "https://api.anthropic.com".to_string());
        let model = entry
            .model
            .clone()
            .unwrap_or_else(|| "claude-opus-4-7".to_string());
        // Default 900s — extended thinking + tool_use loops can run several
        // minutes; reqwest `timeout()` covers the full streaming response.
        let client_timeout = entry.request_timeout_secs.unwrap_or(900);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(client_timeout))
            .build()?;
        let max_tokens = entry
            .max_tokens
            .unwrap_or_else(|| default_max_tokens(&model));
        let thinking = entry.thinking.unwrap_or(true);
        let request = thinking.then(|| thinking_request(&model, max_tokens));
        if request == Some(None) {
            tracing::warn!(
                "[provider.{label}] thinking: {model} is asked without thinking; it needs a \
                 model that can think and max_tokens above {THINKING_BUDGET}"
            );
        }
        if !thinking && thinks_by_default(&model) && thinking_off(&model).is_none() {
            tracing::warn!(
                "[provider.{label}] thinking: {model} may think although thinking = false; \
                 no way to switch it off is known for this model"
            );
        }
        let thinks = matches!(request, Some(Some(_)));
        let temperature = entry
            .temperature
            .filter(|_| takes_temperature(&model, thinks));
        if let Some(t) = entry.temperature.filter(|_| temperature.is_none()) {
            tracing::warn!(
                "[provider.{label}] temperature: {t} is not sent; {model} {}",
                if takes_temperature(&model, false) {
                    "takes one only with thinking = false"
                } else {
                    "takes none"
                }
            );
        }
        Ok(Self {
            api_key,
            base_url,
            model,
            max_tokens,
            thinking,
            prompt_cache: entry.prompt_cache.unwrap_or(false),
            temperature,
            client,
            context,
            tool_loop: ToolLoop::default(),
            kind_label: label,
        })
    }
}

/// `(major, minor)` of a Claude model id, whatever a platform puts around it:
/// `claude-opus-4-7`, `claude-haiku-4-5-20251001`, `claude-3-7-sonnet-…`,
/// `anthropic.claude-…`. `None` for any other model, and for a Claude model
/// without a number.
fn claude_version(model: &str) -> Option<(u32, u32)> {
    let (_, name) = model.split_once("claude-")?;
    let mut numbers = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .skip_while(|part| part.parse::<u32>().is_err())
        // A longer number is a date.
        .map_while(|part| part.parse::<u32>().ok().filter(|_| part.len() < 3));
    let major = numbers.next()?;
    Some((major, numbers.next().unwrap_or(0)))
}

/// The output limit when none is configured. It is a ceiling, not a
/// reservation, and every Claude model since 3.7 takes this one; the earlier
/// ones allow far less.
pub(crate) fn default_max_tokens(model: &str) -> u32 {
    match claude_version(model) {
        Some(version) if version < (3, 7) => 4096,
        _ => 32_000,
    }
}

/// The fixed budget for models that do not decide themselves how long to think:
/// the least the API takes. It has to be below `max_tokens`.
const THINKING_BUDGET: u32 = 1024;

/// The `thinking` field that asks `model` for thinking, `None` if it cannot.
///
/// Claude 4.6 and later models decide themselves how much to think and from 4.7
/// on refuse a budget; the earlier ones know nothing but the budget. What the
/// later ones think comes back empty unless a summary is asked for.
/// Models of other makers behind a compatible server get the older form.
fn thinking_request(model: &str, max_tokens: u32) -> Option<Value> {
    let adaptive = match claude_version(model) {
        Some(version) if version < (3, 7) => return None,
        Some(version) => version >= (4, 6),
        None => model.contains("claude-"),
    };
    if adaptive {
        return Some(json!({"type": "adaptive", "display": "summarized"}));
    }
    (max_tokens > THINKING_BUDGET)
        .then(|| json!({"type": "enabled", "budget_tokens": THINKING_BUDGET}))
}

/// Whether `model` thinks when the request says nothing about it.
fn thinks_by_default(model: &str) -> bool {
    match claude_version(model) {
        Some(version) => version >= (5, 0),
        None => model.contains("claude-"),
    }
}

/// The `thinking` field that switches off the thinking of a model that thinks
/// by default, `None` if none is known. Most of those models refuse any, so a
/// model that is not listed here is sent nothing.
fn thinking_off(model: &str) -> Option<Value> {
    let kind = match claude_version(model)? {
        (5, 0) if model.contains("opus") || model.contains("sonnet") => "disabled",
        (5, 5) if model.contains("haiku") => "disabled",
        // It still writes short notes between its tool calls.
        (5, 5) if model.contains("sonnet") => "between_tools",
        _ => return None,
    };
    Some(json!({ "type": kind }))
}

/// Whether `model` takes a `temperature` other than the default. Claude 4.7 and
/// later models refuse it, the earlier ones only together with thinking.
pub(crate) fn takes_temperature(model: &str, thinks: bool) -> bool {
    match claude_version(model) {
        Some(version) => version < (4, 7) && !thinks,
        None => !model.contains("claude-"),
    }
}

/// Stands before a history whose start compaction has taken away: the service
/// expects a conversation to begin with the user.
const START_LEFT_OUT: &str = "[The start of this conversation was left out.]";

pub(crate) fn to_anthropic_messages(messages: &[Message]) -> (Option<String>, Vec<Value>) {
    let mut system: Option<String> = None;
    let mut out: Vec<Value> = Vec::new();
    for m in &paired(messages) {
        match m {
            Message::System { content } => {
                if let Some(s) = system.as_mut() {
                    s.push('\n');
                    s.push_str(content);
                } else {
                    system = Some(content.clone());
                }
            }
            Message::User { content } => {
                out.push(json!({"role": "user", "content": content}));
            }
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                // A text block without text is refused.
                let blank = content.trim().is_empty();
                if tool_calls.is_empty() {
                    if !blank {
                        out.push(json!({"role": "assistant", "content": content}));
                    }
                    continue;
                }
                let text = (!blank).then(|| json!({"type": "text", "text": content}));
                let calls = tool_calls.iter().map(|call| {
                    json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": as_object(&call.arguments),
                    })
                });
                let blocks: Vec<Value> = text.into_iter().chain(calls).collect();
                out.push(json!({"role": "assistant", "content": blocks}));
            }
            Message::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "is_error": *is_error,
                    "content": content,
                });
                // The results of one assistant message belong into one user
                // message, the next one.
                match out.last_mut().filter(|last| last["role"] == "user") {
                    Some(last) => {
                        if let Some(blocks) = last["content"].as_array_mut() {
                            blocks.push(block);
                        }
                    }
                    None => out.push(json!({"role": "user", "content": [block]})),
                }
            }
        }
    }
    if out.first().is_some_and(|m| m["role"] == "assistant") {
        out.insert(0, json!({"role": "user", "content": START_LEFT_OUT}));
    }
    (system, out)
}

fn ephemeral() -> Value {
    json!({"type": "ephemeral"})
}

/// Add Anthropic `cache_control: {type:"ephemeral"}` breakpoints to a
/// `/v1/messages` request body: the system prompt, the last tool definition,
/// and the final message's last content block. Each section is a no-op when
/// absent. Up to 3 breakpoints (Anthropic allows 4).
pub(crate) fn apply_prompt_cache(body: &mut Value) {
    if let Some(sys) = body.get("system").and_then(|s| s.as_str()) {
        let sys = sys.to_string();
        body["system"] = json!([{
            "type": "text",
            "text": sys,
            "cache_control": ephemeral(),
        }]);
    }
    if let Some(tools) = body.get_mut("tools").and_then(|t| t.as_array_mut()) {
        if let Some(obj) = tools.last_mut().and_then(|t| t.as_object_mut()) {
            obj.insert("cache_control".into(), ephemeral());
        }
    }
    if let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
        if let Some(last) = messages.last_mut() {
            set_cache_control_on_message(last);
        }
    }
}

fn set_cache_control_on_message(msg: &mut Value) {
    match msg.get("content").cloned() {
        Some(Value::String(text)) => {
            msg["content"] = json!([{
                "type": "text",
                "text": text,
                "cache_control": ephemeral(),
            }]);
        }
        Some(Value::Array(mut blocks)) => {
            if let Some(obj) = blocks.last_mut().and_then(|b| b.as_object_mut()) {
                obj.insert("cache_control".into(), ephemeral());
            }
            msg["content"] = Value::Array(blocks);
        }
        _ => {}
    }
}

#[async_trait]
impl Provider for ClaudeProvider {
    fn name(&self) -> &str {
        &self.kind_label
    }

    /// The client names its total timeout in its own debug output, which is
    /// what a test asks for: no request has to go out for it.
    fn client_debug(&self) -> String {
        format!("{:?}", self.client)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            streaming: true,
            tool_use: true,
            thinking: self.thinking,
        }
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn turn_can_move(&self) -> bool {
        true
    }

    fn begin_turn(&self) {
        self.tool_loop.clear();
    }

    async fn complete_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<EventStream<'_>> {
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
        let keeper = self.tool_loop.restore(&mut body);
        let thinking = if self.thinking {
            thinking_request(&self.model, self.max_tokens)
        } else {
            thinking_off(&self.model)
        };
        if let Some(thinking) = thinking {
            body["thinking"] = thinking;
        }
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        if self.prompt_cache {
            apply_prompt_cache(&mut body);
        }

        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        let resp = self
            .client
            .post(url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await?;
        let label = self.kind_label.as_str();
        let resp = ensure_success!(resp, "agent_cli::ai::claude", label, &self.context)?;
        let mut state = ClaudeParseState::new(label, self.max_tokens, Some(keeper));
        Ok(sse_events(
            resp.bytes_stream(),
            label,
            &self.model,
            move |frame| match frame {
                Some(frame) => handle_frame(frame, &mut state),
                None => state.body_ended(),
            },
        ))
    }
}

/// A tool call as it is streamed.
struct PartialCall {
    /// The content block as it was opened, with id and name.
    block: Value,
    /// JSON text.
    input: String,
}

/// Intermediate state for Claude SSE frame processing.
#[derive(Default)]
pub(crate) struct ClaudeParseState {
    /// The kind whose table holds the limit, and the limit, for the notice.
    /// A provider configured in a section of the user's own arrives here under
    /// the name of its section, which is a name only, hence the `String`.
    kind: String,
    max_tokens: u32,
    /// The call of the open block, or a closed one without usable input: the
    /// next frame tells whether the output limit cut it off.
    call: Option<PartialCall>,
    /// The open block of any other type.
    block: Option<Value>,
    /// The blocks so far, to be sent back as they came.
    content: Vec<Value>,
    keeper: Option<Keeper>,
    /// A stop reason has arrived.
    stopped: bool,
}

impl ClaudeParseState {
    pub(crate) fn new(kind: impl Into<String>, max_tokens: u32, keeper: Option<Keeper>) -> Self {
        Self {
            kind: kind.into(),
            max_tokens,
            keeper,
            ..Default::default()
        }
    }

    /// Hand the call over. One whose input is no JSON is sent back without
    /// arguments, as it stands in the history.
    fn finish_call(&mut self) -> Option<ProviderEvent> {
        let mut call = self.call.take()?;
        let text = |key: &str| call.block[key].as_str().unwrap_or("").to_string();
        let (id, name) = (text("id"), text("name"));
        let event = tool_use(id, name, &call.input);
        call.block["input"] = match &event {
            ProviderEvent::ToolUse { args, .. } => as_object(args),
            _ => json!({}),
        };
        self.content.push(call.block);
        Some(event)
    }

    /// A content block begins.
    fn open_block(&mut self, block: Value) {
        if block["type"] == "tool_use" {
            self.call = Some(PartialCall {
                block,
                input: String::new(),
            });
        } else {
            self.block = Some(block);
        }
    }

    /// Add a piece to the open block or call. Text and thinking are passed on
    /// as they come.
    fn block_delta(&mut self, delta: &Value) -> Option<ProviderEvent> {
        match delta["type"].as_str()? {
            "text_delta" => {
                let text = delta["text"].as_str()?;
                self.extend_block("text", text);
                Some(ProviderEvent::Text {
                    delta: text.to_string(),
                })
            }
            "thinking_delta" => {
                // Without a summary the text is empty.
                let text = delta["thinking"].as_str().filter(|t| !t.is_empty())?;
                self.extend_block("thinking", text);
                Some(ProviderEvent::Thinking {
                    text: text.to_string(),
                })
            }
            "signature_delta" => {
                self.extend_block("signature", delta["signature"].as_str()?);
                None
            }
            "input_json_delta" => {
                let call = self.call.as_mut()?;
                call.input.push_str(delta["partial_json"].as_str()?);
                None
            }
            _ => None,
        }
    }

    /// The block that ends is part of the answer. A text block without text
    /// cannot be sent back.
    fn finish_block(&mut self) {
        let blank =
            |b: &Value| b["type"] == "text" && b["text"].as_str().unwrap_or("").trim().is_empty();
        self.content.extend(self.block.take().filter(|b| !blank(b)));
    }

    /// Append streamed text to `field` of the open block.
    fn extend_block(&mut self, field: &str, text: &str) {
        if let Some(block) = self.block.as_mut() {
            match &mut block[field] {
                Value::String(so_far) => so_far.push_str(text),
                empty => *empty = json!(text),
            }
        }
    }

    /// The answer is complete.
    fn finish(&mut self) -> Option<ProviderEvent> {
        let last = self.finish_call();
        if let Some(keeper) = self.keeper.take() {
            keeper.keep(std::mem::take(&mut self.content));
        }
        last
    }

    /// The body has ended without `message_stop`.
    pub(crate) fn body_ended(&mut self) -> FrameOutcome {
        let mut events = Vec::new();
        if self.stopped {
            events.extend(self.finish());
        } else {
            let blocks = self
                .content
                .iter()
                .chain(self.call.as_ref().map(|c| &c.block));
            let calls: Vec<_> = blocks
                .filter(|b| b["type"] == "tool_use")
                .map(|b| b["name"].as_str().unwrap_or(""))
                .collect();
            if !calls.is_empty() {
                events.push(ended_early(&self.kind, &calls));
            }
        }
        FrameOutcome {
            events,
            done: self.stopped,
        }
    }

    /// Changes to the message as a whole; only a stop reason matters. It tells
    /// whether the answer was declined or cut off, which decides about the last
    /// call.
    fn message_delta(&mut self, delta: &Value) -> Vec<ProviderEvent> {
        let mut events = Vec::new();
        if let Some(reason) = delta["stop_reason"].as_str() {
            self.stopped = true;
            if reason == "refusal" {
                events.push(self.refused(&delta["stop_details"]));
            }
            if let Some(line) = self.cut_off(reason) {
                events.push(ProviderEvent::CutOff { message: line });
            }
            events.extend(self.finish_call());
        }
        events
    }

    /// The error for an answer the service declined to give or to finish. None
    /// of its calls may run, and nothing of it is kept.
    fn refused(&mut self, details: &Value) -> ProviderEvent {
        self.call = None;
        self.content.clear();
        let mut message = format!("[provider.{}] refusal: the request was declined", self.kind);
        if let Some(category) = details["category"].as_str() {
            message.push_str(&format!(" ({category})"));
        }
        if let Some(why) = details["explanation"].as_str() {
            message.push_str(&format!(": {why}"));
        }
        ProviderEvent::Error { message }
    }

    /// The line for the user when the answer ended at a limit, if it did. A
    /// call the limit cut off is dropped, since its arguments are incomplete.
    fn cut_off(&mut self, stop_reason: &str) -> Option<String> {
        let mut line = match stop_reason {
            "max_tokens" => format!(
                "[provider.{}] max_tokens: the answer was cut off at {} output tokens",
                self.kind, self.max_tokens
            ),
            "model_context_window_exceeded" => format!(
                "[provider.{}] the answer was cut off: the model's context window is full",
                self.kind
            ),
            _ => return None,
        };
        if let Some(call) = self.call.take() {
            line.push_str(&format!(
                "; its last tool call ({}) is incomplete and was not run",
                call.block["name"].as_str().unwrap_or("")
            ));
        }
        Some(line)
    }
}

/// Interpret a single frame string and return the event sequence and termination flag. Applied to each element after `drain_frames`.
pub(crate) fn handle_frame(frame: &str, state: &mut ClaudeParseState) -> FrameOutcome {
    let mut events = Vec::new();
    if frame.trim() == "[DONE]" {
        events.extend(state.finish());
        events.push(ProviderEvent::Done);
        return FrameOutcome { events, done: true };
    }
    let v: Value = match serde_json::from_str(frame) {
        Ok(v) => v,
        Err(e) => {
            events.push(ProviderEvent::Error {
                message: format!("parse error: {e}"),
            });
            return FrameOutcome {
                events,
                done: false,
            };
        }
    };
    let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match ty {
        "content_block_start" => {
            events.extend(state.finish_call());
            state.open_block(v["content_block"].clone());
        }
        "content_block_delta" => {
            events.extend(state.block_delta(&v["delta"]));
        }
        "content_block_stop" => {
            state.finish_block();
            let complete =
                |c: &PartialCall| serde_json::from_str::<serde::de::IgnoredAny>(&c.input).is_ok();
            if state.call.as_ref().is_some_and(complete) {
                events.extend(state.finish_call());
            }
        }
        "message_delta" => {
            events.extend(state.message_delta(&v["delta"]));
        }
        "message_stop" => {
            events.extend(state.finish());
            events.push(ProviderEvent::Done);
            return FrameOutcome { events, done: true };
        }
        "error" => {
            let msg = v
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("unknown error")
                .to_string();
            // Said once is enough: no call of this answer runs.
            state.call = None;
            state.content.clear();
            events.push(ProviderEvent::Error { message: msg });
        }
        _ => {}
    }
    FrameOutcome {
        events,
        done: false,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ai/claude.rs"]
mod tests;
