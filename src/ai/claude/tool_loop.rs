//! The model's reasoning inside a tool loop.
//!
//! While a turn waits for tool results, the service wants the assistant messages
//! of that turn back as it wrote them, thinking blocks and signatures included.
//! The history has no place for those, so the provider keeps them here for the
//! running turn. A finished turn is sent without its thinking, which is allowed.
//! The messages do not show where a turn begins: a user message behind tool
//! results may be a report that arrived meanwhile, so the agent has to say it.
//!
//! A thinking block is valid only behind the system prompt, tools and messages it
//! was produced after. If one of those has changed (compaction may shorten a
//! result), all thinking of the turn is left out: some of it would be refused.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use serde_json::Value;

/// One answer of the running turn.
struct Kept {
    /// Its place in the messages, and what stood before it.
    at: usize,
    before: u64,
    /// The content blocks as received.
    content: Vec<Value>,
}

#[derive(Clone, Default)]
pub(crate) struct ToolLoop(Arc<Mutex<Vec<Kept>>>);

/// Takes the answer to one request.
pub(crate) struct Keeper {
    kept: ToolLoop,
    at: usize,
    before: u64,
}

impl ToolLoop {
    /// A new turn begins.
    pub(crate) fn clear(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Put the kept answers into the `messages` of the next request.
    pub(crate) fn restore(&self, body: &mut Value) -> Keeper {
        let mut messages = match body["messages"].take() {
            Value::Array(messages) => messages,
            _ => Vec::new(),
        };
        let before = fingerprints(body, &messages);
        let mut kept = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let valid = |k: &Kept| {
            before.get(k.at) == Some(&k.before)
                && messages.get(k.at).is_some_and(|m| {
                    call_ids(&m["content"]).eq(k.content.iter().filter_map(call_id))
                })
        };
        if !kept.iter().all(valid) {
            kept.clear();
        }
        for k in kept.iter() {
            messages[k.at]["content"] = Value::Array(k.content.clone());
        }
        let at = messages.len();
        body["messages"] = Value::Array(messages);
        Keeper {
            kept: self.clone(),
            at,
            before: before[at],
        }
    }
}

impl Keeper {
    /// Keep a complete answer, if it thought before it called tools.
    pub(crate) fn keep(self, content: Vec<Value>) {
        let thought = |b: &Value| b["type"] == "thinking" || b["type"] == "redacted_thinking";
        let unsigned =
            |b: &Value| b["type"] == "thinking" && b["signature"].as_str().unwrap_or("").is_empty();
        if content.iter().any(thought)
            && !content.iter().any(unsigned)
            && content.iter().any(|b| call_id(b).is_some())
        {
            let mut kept = self.kept.0.lock().unwrap_or_else(|e| e.into_inner());
            kept.push(Kept {
                at: self.at,
                before: self.before,
                content,
            });
        }
    }
}

/// For each position in `messages`, and the end, a fingerprint of all before it.
fn fingerprints(body: &Value, messages: &[Value]) -> Vec<u64> {
    let mut hasher = DefaultHasher::new();
    body["system"].to_string().hash(&mut hasher);
    body["tools"].to_string().hash(&mut hasher);
    let mut out = vec![hasher.finish()];
    for message in messages {
        message.to_string().hash(&mut hasher);
        out.push(hasher.finish());
    }
    out
}

fn call_id(block: &Value) -> Option<&str> {
    (block["type"] == "tool_use").then(|| block["id"].as_str().unwrap_or(""))
}

fn call_ids(content: &Value) -> impl Iterator<Item = &str> {
    content.as_array().into_iter().flatten().filter_map(call_id)
}
