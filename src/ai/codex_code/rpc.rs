//! JSON-RPC 2.0 as the app-server speaks it: the messages, why a request can
//! fail, and the answers to what the server asks.

use serde_json::{json, Value};

use super::exec::is_resume_not_found;
use crate::ai::cli_child::StdoutLines;

/// The app-server's words for a thread it does not have: the first on
/// `thread/resume`, the second on `turn/start`.
pub(super) fn is_thread_lost(message: &str) -> bool {
    is_resume_not_found(message) || message.contains("thread not found")
}

/// One message from the server, as its members say: a request carries `method`
/// and `id`, a notification only `method`, an answer only `id`.
pub(super) enum RpcMessage {
    Notice(Option<MethodName>, Value),
    /// The server asks something and waits for an answer with the same id. Its
    /// ids are a numbering of their own, unrelated to ours.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// An answer to one of our requests: its id and its `result`/`error` pair.
    Answer(Value, AnswerPair),
    Malformed,
}

/// A JSON-RPC answer's `result`/`error` pair (`None` = absent). Protocol-wise
/// exactly one is present; the driver treats "neither" as a protocol breach.
pub(super) type AnswerPair = (Option<Value>, Option<JsonRpcError>);

/// A JSON-RPC error object (`{"code":-32600,"message":"..."}`; `data` is an
/// optional extra).
pub(super) struct JsonRpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl JsonRpcError {
    /// Parse an `error` member; `null`/missing shape is an unknown failure.
    fn parse(v: &Value) -> Option<Self> {
        let code = v.get("code")?.as_i64()?;
        let message = v.get("message").and_then(|m| m.as_str())?.to_string();
        Some(Self {
            code,
            message,
            data: v.get("data").cloned(),
        })
    }

    fn display(&self) -> String {
        match &self.data {
            Some(d) => format!("{} (code {}): {}", self.message, self.code, d),
            None => format!("{} (code {})", self.message, self.code),
        }
    }
}

/// The notifications the driver uses; every other name is ignored (the server
/// may add methods, and a `warning` never fails a turn).
fn class_of(method: &str) -> Option<MethodName> {
    match method {
        "item/agentMessage/delta" => Some(MethodName::AgentDelta),
        "item/completed" => Some(MethodName::ItemCompleted),
        "turn/completed" => Some(MethodName::TurnCompleted),
        "error" => Some(MethodName::Error),
        "serverRequest/resolved" => Some(MethodName::RequestResolved),
        _ => None,
    }
}

/// The classified method name.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MethodName {
    /// `item/agentMessage/delta`: `params.delta` is token-grain reply text.
    AgentDelta,
    /// `params.requestId` names a request of the server that is settled: it was
    /// answered, or codex wants no answer any more.
    RequestResolved,
    /// An item is complete (typed item object).
    ItemCompleted,
    /// A turn reached its end: `params.turn.status` is `completed`,
    /// `interrupted` or `failed`.
    TurnCompleted,
    /// `params.error.message`, with `willRetry` telling whether codex goes on.
    /// It never ends the turn: `turn/completed` follows.
    Error,
}

/// Read one link line from the child's stdout into a message class. A line
/// that is not JSON or not a JSON-RPC object is malformed: diagnostics go to
/// stderr, so on stdout it means the stream is corrupt.
pub(super) async fn read_message(out: &mut StdoutLines) -> Option<RpcMessage> {
    let line = match out.next_line().await {
        Ok(Some(line)) => line,
        _ => return None, // EOF: the link is gone.
    };
    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
        return Some(RpcMessage::Malformed);
    };
    let id = v.get("id").filter(|id| !id.is_null());
    if let Some(method) = v.get("method").and_then(|m| m.as_str()) {
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        return Some(match id {
            Some(id) => RpcMessage::Request {
                id: id.clone(),
                method: method.to_string(),
                params,
            },
            None => RpcMessage::Notice(class_of(method), params),
        });
    }
    if let Some(id) = id {
        let err = v.get("error").and_then(JsonRpcError::parse);
        let result = v.get("result").cloned();
        return Some(RpcMessage::Answer(id.clone(), (result, err)));
    }
    Some(RpcMessage::Malformed)
}

/// Build one JSON-RPC 2.0 request line.
pub(super) fn request(id: u64, method: &str, params: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
}

/// Why a request on the link brought no usable answer.
pub(super) enum RpcError {
    /// The request could not be written: the child is gone. The text is the
    /// I/O error and what the child said on stderr.
    Write(String),
    TimedOut(String),
    /// stdout reached its end; the text is the child's stderr.
    Lost(String),
    Malformed(String),
    /// An answer to a request that is not waiting for one.
    OutOfOrder(Value, u64),
    /// An answer with neither or both of `result` and `error`.
    NotAResponse,
    /// The server answered with an error. The only case after which the state
    /// of the link is known, so the only one that keeps it.
    Refused(JsonRpcError),
}

impl RpcError {
    pub(super) fn describe(&self, method: &str) -> String {
        match self {
            Self::Write(e) => format!("app-server write failed: {e}"),
            Self::TimedOut(tail) => {
                format!("app-server link timed out waiting for {method}. {tail}")
            }
            Self::Lost(tail) => {
                format!("app-server link lost (stdout EOF) while waiting for {method}. {tail}")
            }
            Self::Malformed(tail) => {
                format!(
                    "app-server link sent an unparsable line while waiting for {method}. {tail}"
                )
            }
            Self::OutOfOrder(got, want) => format!(
                "app-server replied to id {got} while waiting for id {want} ({method}) — \
                 out-of-order answer"
            ),
            Self::NotAResponse => format!("{method} answer is not a JSON-RPC response"),
            Self::Refused(e) => format!("{method} failed: {}", e.display()),
        }
    }

    /// The server is of a version that does not have `method`. It says so with
    /// the code of any invalid request, so the text decides; the method's name
    /// is part of it, because a bad value of a parameter reads alike.
    pub(super) fn unknown_method(&self, method: &str) -> bool {
        match self {
            Self::Refused(e) => {
                e.code == -32601 || e.message.contains(&format!("unknown variant `{method}`"))
            }
            _ => false,
        }
    }

    /// The child was gone before it took the request.
    pub(super) fn link_was_dead(&self) -> bool {
        matches!(self, Self::Write(_) | Self::Lost(_))
    }

    pub(super) fn thread_lost(&self) -> bool {
        matches!(self, Self::Refused(e) if is_thread_lost(&e.message))
    }
}

/// What reached the turn from the link.
pub(super) enum Incoming {
    Notice(MethodName, Value),
    /// The server asked something and got a refusal; the line to show.
    Refused(String),
    /// `item/tool/call`: the id and the params. Not answered yet, because it
    /// takes the running turn to judge it.
    Call(Value, Value),
}

/// The request by which codex calls a tool of agent-cli.
pub(super) const TOOL_CALL: &str = "item/tool/call";

/// What a call is answered that has no result, because nobody took it or it
/// was given up.
pub(super) const NO_RESULT: &str =
    "no result: agent-cli did not run the call or gave it up halfway";
/// The same for a call the end of its turn cut off.
pub(super) const TURN_OVER: &str = "no result: the turn is over";

/// The answer to a call that is refused outright.
pub(super) fn refused_call() -> Value {
    json!({ "contentItems": [], "success": false })
}

/// The answer line for a request of the server.
pub(super) fn answer_line(id: &Value, result: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}

/// The answer to a request from the server, and what to tell the user.
///
/// Every known request is refused in its own form: approvals are not asked
/// for by agent-cli (`approvalPolicy` is `never` unless configured), and there
/// is nobody to answer a question. A request unknown here gets a JSON-RPC
/// error, never silence, because the turn would wait for the answer.
pub(super) fn refusal(method: &str, params: &Value) -> (std::result::Result<Value, Value>, String) {
    let field = |key: &str| {
        params.get(key).and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Array(words) => Some(
                words
                    .iter()
                    .filter_map(|w| w.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => None,
        })
    };
    let (answer, what) = match method {
        "item/commandExecution/requestApproval" => (
            json!({ "decision": "decline" }),
            ("approval of a command", field("command")),
        ),
        "item/fileChange/requestApproval" => (
            json!({ "decision": "decline" }),
            ("approval of a file change", field("reason")),
        ),
        "item/permissions/requestApproval" => (
            json!({ "permissions": {}, "scope": "turn" }),
            ("more permissions", field("reason")),
        ),
        "item/tool/requestUserInput" => {
            (json!({ "answers": {} }), ("an answer from the user", None))
        }
        "mcpServer/elicitation/request" => (
            json!({ "action": "decline", "content": null, "_meta": null }),
            ("an answer for an MCP server", field("message")),
        ),
        TOOL_CALL => (refused_call(), ("a tool of agent-cli", field("tool"))),
        "execCommandApproval" | "applyPatchApproval" => (
            json!({ "decision": { "denied": { "rejection": "agent-cli grants no approvals" } } }),
            ("approval", field("command").or_else(|| field("reason"))),
        ),
        other => {
            return (
                Err(json!({
                    "code": -32601,
                    "message": format!("agent-cli does not support {other}"),
                })),
                format!(
                    "[codex-cli] codex sent the unknown request {other}; answered with an error"
                ),
            )
        }
    };
    let (what, detail) = what;
    let mut line = format!("[codex-cli] refused: codex asked for {what}");
    if let Some(detail) = detail.filter(|d| !d.trim().is_empty()) {
        let one_line = detail.split_whitespace().collect::<Vec<_>>().join(" ");
        let short: String = one_line.chars().take(200).collect();
        line.push_str(": ");
        line.push_str(&short);
        if short.len() < one_line.len() {
            line.push('…');
        }
    }
    (Ok(answer), line)
}

/// The id of the turn a notification belongs to: `turnId`, or `turn.id` where
/// the whole turn is sent.
pub(super) fn turn_id_of(params: &Value) -> Option<&str> {
    params
        .get("turnId")
        .or_else(|| params.get("turn").and_then(|t| t.get("id")))
        .and_then(|id| id.as_str())
}
