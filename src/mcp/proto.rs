//! Pure, I/O-free helpers for the MCP client: tool-name mangling, JSON-RPC 2.0
//! message construction/parsing, and shaping of `tools/list` / `tools/call`
//! results. Everything here is unit-testable without spawning a process.

use serde_json::{json, Value};

use crate::error::Result;
use crate::tools::ToolOutput;

/// A tool as advertised by an MCP server's `tools/list`.
#[derive(Debug, Clone)]
pub struct McpToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Fold any character that is not `[A-Za-z0-9_]` to `_`, so a server- or
/// tool-name is safe to embed in a namespaced identifier and in the provider
/// wire format. An all-invalid (or empty) input yields a single `_`.
pub fn sanitize_token(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if t.is_empty() {
        "_".to_string()
    } else {
        t
    }
}

/// Namespaced registry key / spec name for an MCP tool: `mcp__<server>__<tool>`.
pub fn mcp_tool_name(server: &str, tool: &str) -> String {
    format!("mcp__{}__{}", sanitize_token(server), sanitize_token(tool))
}

/// A JSON-RPC 2.0 request object.
pub fn jsonrpc_request(id: i64, method: &str, params: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

/// A JSON-RPC 2.0 notification (no `id`, no reply expected).
pub fn jsonrpc_notification(method: &str, params: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
}

/// Parse one line of server output. Returns the correlation `id` (when present)
/// and either the `result` value or a formatted `error` message. A line that is
/// not a reply (e.g. a server-initiated notification with no `id`/`result`)
/// yields `(id, Ok(Value::Null))` and is ignored by the reader.
pub fn parse_jsonrpc_reply(
    line: &str,
) -> Result<(Option<i64>, std::result::Result<Value, String>)> {
    let v: Value = serde_json::from_str(line)?;
    Ok(reply_from_value(&v))
}

/// Same as [`parse_jsonrpc_reply`] but on an already-parsed message value.
fn reply_from_value(v: &Value) -> (Option<i64>, std::result::Result<Value, String>) {
    let id = v.get("id").and_then(|i| i.as_i64());
    if let Some(err) = v.get("error") {
        let msg = err
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error");
        let full = match err.get("code").and_then(|c| c.as_i64()) {
            Some(code) => format!("{msg} (code {code})"),
            None => msg.to_string(),
        };
        return (id, Err(full));
    }
    if let Some(result) = v.get("result") {
        return (id, Ok(result.clone()));
    }
    (id, Ok(Value::Null))
}

/// Parse de-framed SSE `data:` payloads (from `SseAccumulator::drain_frames`)
/// into JSON-RPC messages, skipping any frame that is not valid JSON (blank
/// lines, keepalives, `event:`-only frames).
pub fn sse_frames_to_messages(frames: &[String]) -> Vec<Value> {
    frames
        .iter()
        .filter_map(|f| serde_json::from_str::<Value>(f).ok())
        .collect()
}

/// From a batch of JSON-RPC messages, return the reply matching `id`:
/// `Some(Ok(result))` / `Some(Err(message))` / `None` if not present.
pub fn select_reply_by_id(
    messages: &[Value],
    id: i64,
) -> Option<std::result::Result<Value, String>> {
    for m in messages {
        let (mid, payload) = reply_from_value(m);
        if mid == Some(id) {
            return Some(payload);
        }
    }
    None
}

/// Assemble the header list for an HTTP MCP request: the fixed `Content-Type` /
/// `Accept`, then static headers, then optional Bearer / session-id / protocol
/// version. Pure so it can be unit-tested without a client.
pub fn http_request_headers(
    static_pairs: &[(String, String)],
    bearer: Option<&str>,
    session_id: Option<&str>,
    protocol_version: Option<&str>,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![
        ("Content-Type".into(), "application/json".into()),
        (
            "Accept".into(),
            "application/json, text/event-stream".into(),
        ),
    ];
    for (k, v) in static_pairs {
        out.push((k.clone(), v.clone()));
    }
    if let Some(b) = bearer {
        out.push(("Authorization".into(), format!("Bearer {b}")));
    }
    if let Some(s) = session_id {
        out.push(("Mcp-Session-Id".into(), s.to_string()));
    }
    if let Some(p) = protocol_version {
        out.push(("MCP-Protocol-Version".into(), p.to_string()));
    }
    out
}

/// Extract the tool definitions from a `tools/list` result. Tools without a
/// non-empty `name` are skipped; a missing `inputSchema` defaults to an empty
/// object schema.
pub fn parse_tools_list(result: &Value) -> Vec<McpToolDef> {
    let mut defs = Vec::new();
    if let Some(arr) = result.get("tools").and_then(|t| t.as_array()) {
        for t in arr {
            let name = match t.get("name").and_then(|n| n.as_str()) {
                Some(n) if !n.is_empty() => n.to_string(),
                _ => continue,
            };
            let description = t
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("")
                .to_string();
            let input_schema = t
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object" }));
            defs.push(McpToolDef {
                name,
                description,
                input_schema,
            });
        }
    }
    defs
}

/// Flatten a `tools/call` result's `content` blocks into a `ToolOutput`. Text
/// blocks are concatenated; non-text blocks are noted by type. An `isError:
/// true` result becomes `ToolOutput::err`.
pub fn flatten_tool_result(result: &Value) -> ToolOutput {
    let is_error = result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut parts: Vec<String> = Vec::new();
    if let Some(arr) = result.get("content").and_then(|c| c.as_array()) {
        for block in arr {
            match block.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    if let Some(s) = block.get("text").and_then(|t| t.as_str()) {
                        parts.push(s.to_string());
                    }
                }
                Some(other) => parts.push(format!("[{other} content]")),
                None => {}
            }
        }
    }

    let text = if !parts.is_empty() {
        parts.join("\n")
    } else if let Some(sc) = result.get("structuredContent") {
        sc.to_string()
    } else {
        String::new()
    };

    if is_error {
        ToolOutput::err(if text.is_empty() {
            "tool reported an error".to_string()
        } else {
            text
        })
    } else {
        ToolOutput::ok(text)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/mcp/proto.rs"]
mod tests;
