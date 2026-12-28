//! OpenAI Chat Completions wire helpers shared by the OpenAI-compatible
//! backends (`codex` and the kinds on its wire, `opencode` cloud, `llama.cpp`):
//! the message mapping and the streaming (`[DONE]`-terminated SSE) frame parser.

use serde_json::{json, Value};

use crate::ai::pairing::{as_object, paired};
use crate::ai::stream::FrameOutcome;
use crate::ai::{ended_early, length_notice, stream_error, tool_use, Message, ProviderEvent};

/// Chat-completions message mapping without the reasoning of earlier answers.
pub(crate) fn to_plain_openai_messages(messages: &[Message]) -> Vec<Value> {
    to_openai_messages(messages, false)
}

/// Chat-completions message mapping. With `reasoning`, an assistant message
/// carries its `reasoning_content`: DeepSeek thinking mode answers HTTP 400
/// "The `reasoning_content` in the thinking mode must be passed back to the
/// API." without it.
pub(crate) fn to_openai_messages(messages: &[Message], reasoning: bool) -> Vec<Value> {
    let mut out = Vec::new();
    for m in paired(messages) {
        match m {
            Message::System { content } => {
                out.push(json!({"role": "system", "content": content}));
            }
            Message::User { content } => {
                out.push(json!({"role": "user", "content": content}));
            }
            Message::Assistant {
                content,
                tool_calls,
                reasoning_content,
            } => {
                let thought = reasoning_content.filter(|_| reasoning);
                if content.is_empty() && tool_calls.is_empty() && thought.is_none() {
                    continue;
                }
                let mut msg = json!({"role": "assistant"});
                if let Some(r) = thought {
                    msg["reasoning_content"] = json!(r);
                }
                // Null content is accepted alongside tool_calls; a tool-only
                // turn has no prose.
                msg["content"] = if content.is_empty() {
                    Value::Null
                } else {
                    json!(content)
                };
                if !tool_calls.is_empty() {
                    let calls = tool_calls.iter().map(|tc| {
                        json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                // OpenAI requires `arguments` as a JSON string, and
                                // servers want an object in it.
                                "arguments": as_object(&tc.arguments).to_string(),
                            }
                        })
                    });
                    msg["tool_calls"] = calls.collect();
                }
                out.push(msg);
            }
            Message::ToolResult {
                tool_use_id,
                content,
                ..
            } => {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_use_id,
                    "content": content,
                }));
            }
        }
    }
    out
}

/// A tool call whose pieces are still arriving.
#[derive(Default)]
struct PartialCall {
    index: Option<u64>,
    id: String,
    name: String,
    /// JSON text.
    arguments: String,
}

impl PartialCall {
    fn is_half(&self) -> bool {
        !self.arguments.trim().is_empty()
            && serde_json::from_str::<serde::de::IgnoredAny>(&self.arguments).is_err()
    }
}

/// Intermediate state for OpenAI Chat Completions stream parsing.
#[derive(Default)]
pub(crate) struct OpenAiParseState {
    /// The configured kind, for the notices. A provider configured in a section
    /// of the user's own arrives here under the name of its section, which is a
    /// name only, hence the `String`.
    kind: String,
    calls: Vec<PartialCall>,
    /// What the model says instead of an answer it refuses to give.
    refusal: String,
    /// The end of the answer has been reported; some servers repeat it.
    ended: bool,
    /// A finish reason has arrived.
    finished: bool,
}

impl OpenAiParseState {
    pub(crate) fn new(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            ..Default::default()
        }
    }

    /// Take in one element of `delta.tool_calls`. Its `index` says which call it
    /// belongs to. A new id under a known index, or a head without an index,
    /// opens another call: not every server counts.
    fn take_in(&mut self, piece: &Value) {
        let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or("").to_string();
        let function = piece.get("function");
        let index = piece.get("index").and_then(Value::as_u64);
        let id = text(piece.get("id"));
        let name = text(function.and_then(|f| f.get("name")));
        let arguments = text(function.and_then(|f| f.get("arguments")));

        let known = match index {
            Some(_) => self.calls.iter().rposition(|c| c.index == index),
            None => self.calls.len().checked_sub(1),
        };
        let continues = known.filter(|&at| {
            let call = &self.calls[at];
            if id.is_empty() {
                index.is_some() || name.is_empty() || call.name.is_empty()
            } else {
                call.id.is_empty() || call.id == id
            }
        });
        let at = continues.unwrap_or_else(|| {
            self.calls.push(PartialCall {
                index,
                ..Default::default()
            });
            self.calls.len() - 1
        });
        let call = &mut self.calls[at];
        if call.id.is_empty() {
            call.id = id;
        }
        if call.name.is_empty() {
            call.name = name;
        }
        call.arguments.push_str(&arguments);
    }

    /// The error for an answer that was refused or withheld, if it was. None of
    /// its calls may run.
    fn refused(&mut self, reason: &str) -> Option<ProviderEvent> {
        let refusal = std::mem::take(&mut self.refusal);
        let why = if !refusal.is_empty() {
            format!("refusal: {refusal}")
        } else if reason == "content_filter" {
            "content_filter: the service withheld the answer or the rest of it".to_string()
        } else {
            return None;
        };
        self.calls.clear();
        self.ended = true;
        Some(ProviderEvent::Error {
            message: format!("[provider.{}] {why}", self.kind),
        })
    }

    /// The answer ended at a limit: hand over the complete calls and the notice.
    /// The limit cuts what was written last, so of the calls without arguments
    /// only the last one is in doubt.
    fn cut_off(&mut self) -> Vec<ProviderEvent> {
        let mut message = length_notice(&self.kind);
        let bare = |c: &PartialCall| c.arguments.trim().is_empty();
        let last = self.calls.pop_if(|c| bare(c));
        let (half, whole) = std::mem::take(&mut self.calls)
            .into_iter()
            .partition::<Vec<_>, _>(PartialCall::is_half);
        self.calls = whole;
        for call in half.iter().chain(&last) {
            message.push_str(&format!(
                "; its tool call ({}) is incomplete and was not run",
                call.name
            ));
        }
        let mut events: Vec<_> = self.flush().collect();
        events.push(ProviderEvent::CutOff { message });
        events
    }

    /// The calls collected so far, in the order of their index. A call the
    /// server gave no id gets one, because its result has to name it.
    fn flush(&mut self) -> impl Iterator<Item = ProviderEvent> {
        let mut calls = std::mem::take(&mut self.calls);
        calls.sort_by_key(|c| c.index);
        calls.into_iter().filter(|c| !c.name.is_empty()).map(|c| {
            let id = if c.id.is_empty() {
                format!("call_{}", ulid::Ulid::new())
            } else {
                c.id
            };
            tool_use(id, c.name, &c.arguments)
        })
    }

    /// The body has ended without `[DONE]`. Without a finish reason either, the
    /// calls may be incomplete, and none may run.
    pub(crate) fn body_ended(&mut self) -> FrameOutcome {
        let mut events: Vec<_> = self.flush().collect();
        if !self.finished && !events.is_empty() {
            let names = events.iter().filter_map(|e| match e {
                ProviderEvent::ToolUse { name, .. }
                | ProviderEvent::UnreadableCall { name, .. } => Some(name.as_str()),
                _ => None,
            });
            events = vec![ended_early(&self.kind, &names.collect::<Vec<_>>())];
        }
        FrameOutcome {
            events,
            done: self.finished,
        }
    }
}

/// Pure parser for one chat-completions SSE frame: text deltas, incrementally
/// assembled `tool_calls`, and a `[DONE]` terminator. Invalid JSON is
/// silently skipped. With `reasoning`, `delta.reasoning_content` (DeepSeek
/// thinking mode) is surfaced as `Thinking` so process_turn can accumulate
/// and echo it back — the endpoint rejects the next request if the prior
/// assistant turn omits it.
pub(crate) fn handle_openai_frame(
    frame: &str,
    state: &mut OpenAiParseState,
    reasoning: bool,
) -> FrameOutcome {
    let mut events = Vec::new();
    if frame.trim() == "[DONE]" {
        events.extend(state.flush());
        events.push(ProviderEvent::Done);
        return FrameOutcome { events, done: true };
    }
    let v: Value = match serde_json::from_str(frame) {
        Ok(v) => v,
        Err(_) => {
            return FrameOutcome {
                events,
                done: false,
            }
        }
    };
    // The service gave up. Nothing after it counts, and no call runs.
    if let Some(error) = stream_error(&state.kind, &v) {
        events.push(error);
        return FrameOutcome { events, done: true };
    }
    let choice = v
        .get("choices")
        .and_then(|c| c.get(0))
        .cloned()
        .unwrap_or(Value::Null);
    let delta = choice.get("delta").cloned().unwrap_or(Value::Null);
    if reasoning {
        if let Some(r) = delta.get("reasoning_content").and_then(|c| c.as_str()) {
            if !r.is_empty() {
                events.push(ProviderEvent::Thinking {
                    text: r.to_string(),
                });
            }
        }
    }
    if let Some(text) = delta.get("content").and_then(|c| c.as_str()) {
        if !text.is_empty() {
            events.push(ProviderEvent::Text {
                delta: text.to_string(),
            });
        }
    }
    if let Some(text) = delta["refusal"].as_str() {
        state.refusal.push_str(text);
    }
    if let Some(arr) = delta.get("tool_calls").and_then(|c| c.as_array()) {
        for piece in arr {
            state.take_in(piece);
        }
    }
    if let Some(reason) = choice.get("finish_reason").and_then(|s| s.as_str()) {
        state.finished |= !reason.is_empty();
        if !state.ended {
            events.extend(state.refused(reason));
        }
        match reason {
            "tool_calls" => events.extend(state.flush()),
            "length" if !std::mem::replace(&mut state.ended, true) => {
                events.extend(state.cut_off());
            }
            _ => {}
        }
    }
    FrameOutcome {
        events,
        done: false,
    }
}
