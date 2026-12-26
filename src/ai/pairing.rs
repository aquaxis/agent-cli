//! Tool calls and their results go to a service in pairs or not at all: it
//! refuses a request with one half missing.

use crate::ai::{Message, ToolCall};

/// The history as it can be sent: each assistant message keeps the calls
/// answered in the results right after it, and those results stand in the order
/// of the calls. A half without its other one (compaction or a broken-off turn
/// may have taken that) is left out, and so is an assistant message with
/// nothing left in it.
pub(crate) fn paired(messages: &[Message]) -> Vec<Message> {
    let mut out = Vec::with_capacity(messages.len());
    let mut rest = messages.iter().peekable();
    while let Some(message) = rest.next() {
        let Message::Assistant {
            content,
            tool_calls,
            reasoning_content,
        } = message
        else {
            // Results with a call are taken together with it, below.
            if !matches!(message, Message::ToolResult { .. }) {
                out.push(message.clone());
            }
            continue;
        };
        let mut results = Vec::new();
        while let Some(result) = rest.next_if(|m| matches!(m, Message::ToolResult { .. })) {
            results.push(result);
        }
        // Each result answers one call, also where a server gave no ids and all
        // of them are empty.
        let (calls, answers): (Vec<ToolCall>, Vec<Message>) = tool_calls
            .iter()
            .filter_map(|call| {
                let at = results.iter().position(|r| {
                    matches!(r, Message::ToolResult { tool_use_id, .. } if *tool_use_id == call.id)
                })?;
                Some((call.clone(), results.remove(at).clone()))
            })
            .unzip();
        if !content.is_empty() || !calls.is_empty() || reasoning_content.is_some() {
            out.push(Message::Assistant {
                content: content.clone(),
                tool_calls: calls,
                reasoning_content: reasoning_content.clone(),
            });
            out.extend(answers);
        }
    }
    out
}

/// The arguments of a call for a wire that takes nothing but an object.
pub(crate) fn as_object(arguments: &serde_json::Value) -> serde_json::Value {
    if arguments.is_object() {
        arguments.clone()
    } else {
        serde_json::json!({})
    }
}
