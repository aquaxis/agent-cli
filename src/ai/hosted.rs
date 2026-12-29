//! agent-cli's own tools, offered to the programs that run their own agent
//! loop (`claude-cli`, `codex-cli`).
//!
//! This is the pure part both backends share: which tools are offered and
//! under which names ([`Offer`]), the JSON Codex wants for them, and the MCP
//! server Claude Code talks to over its control channel. Nothing here does
//! I/O, waits, or runs a tool: a call comes out as a name with its arguments,
//! and its result goes back in as a text with an error flag.
//!
//! Both programs hold the call in the pipe agent-cli already has: Codex sends
//! the request `item/tool/call`, Claude Code a `control_request` with an MCP
//! message in it. Neither needs a server, a port or a further process.

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::ai::opencode::flatten_history;
use crate::ai::{Message, ToolSpec};
use crate::config::Config;
use crate::tools::ToolRegistry;

/// What is offered when `agent_tools` is not written: the tools for reaching
/// other agents, which neither program has a counterpart for.
pub(crate) const DEFAULT_AGENT_TOOLS: &[&str] = &["send_to", "list_agents", "stop_agent"];

/// In `agent_tools`: every tool.
const ALL: &str = "all";
/// In `agent_tools`: every tool of the `[mcp]` servers.
const MCP: &str = "mcp";
/// How agent-cli's names for the tools of `[mcp]` servers begin.
const MCP_PREFIX: &str = "mcp__";

/// Tools whose meaning depends on what "agent" means. Both programs have
/// sub-agents of their own.
const ABOUT_AGENTS: &[&str] = &["send_to", "list_agents", "stop_agent", "spawn"];

/// Tools that do what codex's sandbox restricts, but run in agent-cli.
const OUTSIDE_SANDBOX: &[&str] = &[
    "bash", "monitor", "write", "edit", "webfetch", "read", "glob", "grep",
];

/// The namespace the tools have in Codex.
const CODEX_NAMESPACE: &str = "agent_cli";
/// The name of the MCP server Claude Code sees.
pub(crate) const MCP_SERVER: &str = "agent-cli";
/// The entry for `--allowed-tools`: agent-cli asks the user itself.
pub(crate) const CLAUDE_ALLOW_RULE: &str = "mcp__agent-cli__*";
/// What Claude Code puts before a tool's name.
const CLAUDE_PREFIX: &str = "mcp__agent-cli__";

/// The longest name either program accepts. One name that breaks the rules
/// makes the whole request fail, not only the tool.
const MAX_NAME: usize = 128;

/// Said once about all tools: the namespace's description in Codex, the
/// server's instructions in Claude Code.
const ABOUT: &str = "Tools of agent-cli, the program this session runs in. \
\"Agent\" in them means an agent-cli agent: a session of agent-cli of its own, \
not one of your sub-agents.";

/// The program the tools are offered to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Program {
    ClaudeCode,
    Codex,
}

impl Program {
    fn kind(self) -> &'static str {
        match self {
            Program::ClaudeCode => "claude-cli",
            Program::Codex => "codex-cli",
        }
    }

    /// How long a tool's name may be, so that the full name fits.
    fn max_name(self) -> usize {
        match self {
            Program::ClaudeCode => MAX_NAME - CLAUDE_PREFIX.len(),
            Program::Codex => MAX_NAME,
        }
    }
}

#[derive(Debug, Clone)]
struct HostedTool {
    /// agent-cli's name, under which the tool is run.
    name: String,
    /// The name the program is told.
    wire: String,
    description: String,
    schema: Value,
}

/// The tools offered to one program, sorted by name.
#[derive(Debug, Clone)]
pub(crate) struct Offer {
    program: Program,
    tools: Vec<HostedTool>,
}

/// Identifies what was offered: equal exactly when names, descriptions and
/// schemas are. The order of `agent_tools` and of the tool specs has no effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fingerprint(String);

impl Offer {
    /// Choose from `specs`, the tools that exist for this agent, those that
    /// `agent_tools` names. Without that key the default list applies if
    /// `default_applies`, otherwise nothing is offered.
    ///
    /// Also returns the notices for the user: names that are no tool here, and
    /// tools whose name the program would refuse. With no `specs` at all (the
    /// request that condenses the history) nothing is offered and nothing said.
    pub(crate) fn select(
        program: Program,
        agent_tools: Option<&[String]>,
        default_applies: bool,
        specs: &[ToolSpec],
    ) -> (Offer, Vec<String>) {
        let mut notices = Vec::new();
        let mut chosen: Vec<&ToolSpec> = Vec::new();
        if !specs.is_empty() {
            match agent_tools {
                Some(names) => {
                    let mut seen = HashSet::new();
                    for name in names.iter().filter(|n| seen.insert(n.as_str())) {
                        let before = chosen.len();
                        chosen.extend(specs.iter().filter(|s| match name.as_str() {
                            ALL => true,
                            MCP => s.name.starts_with(MCP_PREFIX),
                            other => s.name == other,
                        }));
                        if chosen.len() == before {
                            notices.push(not_a_tool(program, name));
                        }
                    }
                }
                None if default_applies => chosen.extend(
                    specs
                        .iter()
                        .filter(|s| DEFAULT_AGENT_TOOLS.contains(&s.name.as_str())),
                ),
                None => {}
            }
        }
        chosen.sort_by(|a, b| a.name.cmp(&b.name));
        chosen.dedup_by(|a, b| a.name == b.name);

        let names: Vec<&str> = chosen.iter().map(|s| s.name.as_str()).collect();
        let wires = match program {
            Program::ClaudeCode => names.iter().map(|n| n.to_string()).collect(),
            Program::Codex => codex_names(&names),
        };
        let mut tools = Vec::new();
        for (spec, wire) in chosen.into_iter().zip(wires) {
            if let Err(why) = check_name(&wire, program.max_name()) {
                notices.push(format!(
                    "[provider.{}] agent_tools: \"{}\" is not offered: {why}",
                    program.kind(),
                    spec.name
                ));
                continue;
            }
            tools.push(HostedTool {
                name: spec.name.clone(),
                wire,
                description: describe(spec),
                schema: object_schema(&spec.schema),
            });
        }
        (Offer { program, tools }, notices)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// agent-cli's names of the offered tools.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.tools.iter().map(|t| t.name.as_str())
    }

    pub(crate) fn fingerprint(&self) -> Fingerprint {
        let tools: Vec<Value> = self
            .tools
            .iter()
            .map(|t| json!([t.name, t.wire, t.description, t.schema]))
            .collect();
        Fingerprint(Value::Array(tools).to_string())
    }

    /// The notice for tools that get around codex's sandbox; `None` when there
    /// are none, or no sandbox. `sandbox` is the value in effect, so
    /// `danger-full-access` when `bypass_sandbox_and_approvals` is set.
    pub(crate) fn sandbox_notice(&self, sandbox: &str) -> Option<String> {
        if self.program != Program::Codex || sandbox == "danger-full-access" {
            return None;
        }
        let outside: Vec<&str> = self
            .names()
            .filter(|n| OUTSIDE_SANDBOX.contains(n))
            .collect();
        (!outside.is_empty()).then(|| {
            format!(
                "[provider.codex-cli] agent_tools: agent-cli runs {} itself, outside codex's \
                 sandbox (\"{sandbox}\"); only [permissions] and your approval limit them",
                outside.join(", ")
            )
        })
    }

    fn local_name(&self, wire: &str) -> Option<&str> {
        self.tools
            .iter()
            .find(|t| t.wire == wire)
            .map(|t| t.name.as_str())
    }

    // --- Codex ---------------------------------------------------------------

    /// `dynamicTools` for `thread/start`; `None` when nothing is offered,
    /// because codex refuses a namespace without tools.
    pub(crate) fn dynamic_tools(&self) -> Option<Value> {
        if self.is_empty() {
            return None;
        }
        let tools: Vec<Value> = self
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "name": t.wire,
                    "description": t.description,
                    "inputSchema": t.schema,
                })
            })
            .collect();
        Some(json!([{
            "type": "namespace",
            "name": CODEX_NAMESPACE,
            "description": ABOUT,
            "tools": tools,
        }]))
    }

    /// The call in the params of `item/tool/call`. It must belong to the
    /// running turn and name an offered tool; otherwise `Err` holds the
    /// finished `result` for the request.
    pub(crate) fn codex_call(
        &self,
        params: &Value,
        thread: &str,
        turn: &str,
    ) -> Result<ToolRequest, Value> {
        let refuse = |why: String| Err(codex_result(&why, true));
        let field = |key: &str| params.get(key).and_then(Value::as_str);
        if field("threadId") != Some(thread) || field("turnId") != Some(turn) {
            return refuse("not run: the call does not belong to the running turn".into());
        }
        let Some(tool) = field("tool") else {
            return refuse("not run: the call names no tool".into());
        };
        let known = (field("namespace") == Some(CODEX_NAMESPACE))
            .then(|| self.local_name(tool))
            .flatten();
        let Some(name) = known else {
            return refuse(unknown_tool(tool));
        };
        match arguments(params) {
            Ok(args) => Ok(ToolRequest {
                name: name.to_string(),
                args,
            }),
            Err(why) => refuse(why),
        }
    }

    // --- Claude Code ---------------------------------------------------------

    /// The value for `--mcp-config`; `None` when nothing is offered. The type
    /// `sdk` means that the server is the process that started Claude Code.
    pub(crate) fn mcp_config(&self) -> Option<String> {
        (!self.is_empty()).then(|| {
            json!({ "mcpServers": { MCP_SERVER: {
                "type": "sdk",
                "name": MCP_SERVER,
                // In the first turn, and not behind Claude Code's tool search.
                "alwaysLoad": true,
            }}})
            .to_string()
        })
    }

    /// Handle one parsed line of Claude Code's output; `None` when it is not a
    /// request to agent-cli and belongs to the ordinary parser.
    pub(crate) fn claude_line(&self, line: &Value) -> Option<Control> {
        match line.get("type").and_then(Value::as_str)? {
            "control_cancel_request" => Some(match id_of(line, "request_id") {
                Some(id) => Control::Cancel {
                    call: Cancelled::Request(id),
                    answer: None,
                },
                None => Control::Unanswerable,
            }),
            "control_request" => Some(match id_of(line, "request_id") {
                Some(id) => self.control_request(id, line.get("request").unwrap_or(&Value::Null)),
                None => Control::Unanswerable,
            }),
            _ => None,
        }
    }

    fn control_request(&self, request_id: Value, request: &Value) -> Control {
        let message = match mcp_message(request) {
            Ok(message) => message,
            Err(why) => return Control::Answer(control_error(&request_id, &why)),
        };
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return without_method(&request_id, message);
        };
        let params = message.get("params").unwrap_or(&Value::Null);
        let Some(raw_id) = message.get("id") else {
            return notification(&request_id, method, params);
        };
        let Some(rpc_id) = id_of(message, "id") else {
            return Control::Answer(rpc_error(
                &request_id,
                raw_id,
                -32600,
                "the id is neither a string nor a number",
            ));
        };
        let result = |result: Value| Control::Answer(rpc_result(&request_id, &rpc_id, result));
        match method {
            "initialize" => result(json!({
                "protocolVersion": negotiate(params.get("protocolVersion")),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": MCP_SERVER, "version": env!("CARGO_PKG_VERSION") },
                "instructions": ABOUT,
            })),
            "ping" => result(json!({})),
            "tools/list" => result(json!({ "tools": self.mcp_tools() })),
            "tools/call" => self.mcp_call(request_id, rpc_id, params),
            other => Control::Answer(rpc_error(
                &request_id,
                &rpc_id,
                -32601,
                &format!("agent-cli does not support {other}"),
            )),
        }
    }

    /// The offered tools as `tools/list` names them.
    fn mcp_tools(&self) -> Vec<Value> {
        self.tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.wire,
                    "description": t.description,
                    "inputSchema": t.schema,
                })
            })
            .collect()
    }

    /// The call in the params of `tools/call`, or the answer that refuses it.
    fn mcp_call(&self, request_id: Value, rpc_id: Value, params: &Value) -> Control {
        let Some(tool) = params.get("name").and_then(Value::as_str) else {
            return Control::Answer(rpc_error(
                &request_id,
                &rpc_id,
                -32602,
                "the call names no tool",
            ));
        };
        // A result, not a protocol error, so that the model sees it.
        let refuse =
            |why: &str| Control::Answer(rpc_result(&request_id, &rpc_id, mcp_result(why, true)));
        let Some(name) = self.local_name(tool) else {
            return refuse(&unknown_tool(tool));
        };
        match arguments(params) {
            Ok(args) => Control::Call(PendingCall {
                tool: ToolRequest {
                    name: name.to_string(),
                    args,
                },
                request_id,
                rpc_id,
            }),
            Err(why) => refuse(&why),
        }
    }
}

/// The MCP message in a control request to agent-cli's server; `Err` says why
/// there is none.
fn mcp_message(request: &Value) -> Result<&Value, String> {
    match request.get("subtype").and_then(Value::as_str) {
        Some("mcp_message") => {}
        Some(other) => {
            return Err(format!(
                "agent-cli does not support the control request {other}"
            ))
        }
        None => return Err("the control request has no subtype".into()),
    }
    let Some(server) = request.get("server_name").and_then(Value::as_str) else {
        return Err("the MCP message has no server_name".into());
    };
    let Some(message) = request.get("message").filter(|m| m.is_object()) else {
        return Err("the MCP message is not a JSON object".into());
    };
    if server != MCP_SERVER {
        return Err(format!("agent-cli has no MCP server \"{server}\""));
    }
    Ok(message)
}

/// An answer to a request; agent-cli sends none, so it is only acknowledged.
/// Anything else without a method is no JSON-RPC message.
fn without_method(request_id: &Value, message: &Value) -> Control {
    if message.get("result").is_some() || message.get("error").is_some() {
        return Control::Answer(acknowledge(request_id));
    }
    Control::Answer(rpc_error(
        request_id,
        message.get("id").unwrap_or(&Value::Null),
        -32600,
        "the message has no method",
    ))
}

/// A notification. Whatever it says, nothing is run for it.
fn notification(request_id: &Value, method: &str, params: &Value) -> Control {
    let cancelled = (method == "notifications/cancelled")
        .then(|| id_of(params, "requestId"))
        .flatten();
    match cancelled {
        Some(id) => Control::Cancel {
            call: Cancelled::Message(id),
            answer: Some(acknowledge(request_id)),
        },
        None => Control::Answer(acknowledge(request_id)),
    }
}

/// What can be said of `agent_tools` when the backend is built: the names to
/// check and the tools to check them against. In the interactive start the turns
/// run in a sub-agent, whose stderr nobody sees, so a wrong name has to be told
/// by then. The tools of `[mcp]` servers are known only with the first request;
/// where there are servers, `mcp` and the names of such tools wait for it.
pub(crate) fn known_at_start(names: &[String], cfg: &Config) -> (Vec<String>, Vec<ToolSpec>) {
    let of_a_server = |name: &str| name == MCP || name.starts_with(MCP_PREFIX);
    let names = names
        .iter()
        .filter(|n| cfg.mcp.servers.is_empty() || !of_a_server(n))
        .cloned()
        .collect();
    let start = &cfg.start;
    let tools = ToolRegistry::build(
        cfg,
        start.allowed_tools.as_deref(),
        start.denied_tools.as_deref(),
    );
    (names, tools.specs())
}

/// The system prompt and the labelled transcript. The calls a
/// program had agent-cli run are named in it, so that their results have an origin.
pub(crate) fn transcript(messages: &[Message]) -> (Option<String>, String) {
    let named: Vec<Message> = messages
        .iter()
        .map(|m| match m {
            Message::Assistant {
                content,
                tool_calls,
                reasoning_content,
            } if !tool_calls.is_empty() => {
                let calls = tool_calls
                    .iter()
                    .map(|c| format!("(tool call: {} {})", c.name, c.arguments));
                let said = (!content.is_empty()).then(|| content.clone());
                Message::Assistant {
                    content: said.into_iter().chain(calls).collect::<Vec<_>>().join("\n"),
                    tool_calls: tool_calls.clone(),
                    reasoning_content: reasoning_content.clone(),
                }
            }
            other => other.clone(),
        })
        .collect();
    flatten_history(&named)
}

/// A tool to run, under agent-cli's name. The arguments are a JSON object.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ToolRequest {
    pub name: String,
    pub args: Value,
}

/// The `result` that answers `item/tool/call`.
pub(crate) fn codex_result(text: &str, is_error: bool) -> Value {
    json!({
        "contentItems": [{ "type": "inputText", "text": text }],
        "success": !is_error,
    })
}

/// What a request of Claude Code asks of the backend. Lines are complete JSON
/// documents without the line feed at the end.
#[derive(Debug)]
pub(crate) enum Control {
    /// Write this line; nothing else to do.
    Answer(String),
    /// Run the tool, then write the line [`PendingCall::answer`] gives.
    Call(PendingCall),
    /// Drop the call that [`PendingCall::is`] this one, without an answer to
    /// it. `answer` is the line for the message that said so, if it wants one.
    Cancel {
        call: Cancelled,
        answer: Option<String>,
    },
    /// The request has no id, so no answer could reach it.
    Unanswerable,
}

/// Which call was cancelled: named by the id of the control request, or by the
/// id of the MCP message in it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Cancelled {
    Request(Value),
    Message(Value),
}

/// A call of Claude Code that waits for its result.
#[derive(Debug)]
pub(crate) struct PendingCall {
    pub tool: ToolRequest,
    request_id: Value,
    rpc_id: Value,
}

impl PendingCall {
    pub(crate) fn is(&self, call: &Cancelled) -> bool {
        match call {
            Cancelled::Request(id) => *id == self.request_id,
            Cancelled::Message(id) => *id == self.rpc_id,
        }
    }

    pub(crate) fn request_id(&self) -> &Value {
        &self.request_id
    }

    /// The line with the tool's result. Takes the call, because it is answered
    /// once.
    pub(crate) fn answer(self, text: &str, is_error: bool) -> String {
        rpc_result(&self.request_id, &self.rpc_id, mcp_result(text, is_error))
    }
}

/// The calls passed on so far to be run, for the life of the child: a program
/// that repeats a request must not have its tool run twice.
#[derive(Debug, Default)]
pub(crate) struct SeenCalls(HashSet<String>);

impl SeenCalls {
    /// Whether this id of a request comes for the first time.
    pub(crate) fn first_request(&mut self, id: &Value) -> bool {
        self.0.insert(id.to_string())
    }

    /// The same for the MCP message in a request of Claude Code, which would
    /// have a new request around it. Only a message that is the same as a whole
    /// counts: a client that connects anew numbers its messages from the start.
    pub(crate) fn first_message(&mut self, call: &PendingCall) -> bool {
        let message = json!([call.rpc_id, call.tool.name, call.tool.args]);
        self.0.insert(message.to_string())
    }
}

fn not_a_tool(program: Program, name: &str) -> String {
    let kind = program.kind();
    if name == MCP {
        return format!(
            "[provider.{kind}] agent_tools: \"mcp\" offers nothing: there are no tools of [mcp] servers"
        );
    }
    format!(
        "[provider.{kind}] agent_tools: \"{name}\" is no tool of this agent and is not offered \
         ([tools] enabled, the persona and [mcp] decide which tools there are)"
    )
}

/// What a repeated request is told once the first one has been answered.
pub(crate) const REPEATED: &str = "not run: this call was made before and is not run twice";

fn unknown_tool(name: &str) -> String {
    format!("not run: agent-cli offers no tool \"{name}\"")
}

/// The names for Codex, in the order of `names`, which are distinct.
///
/// Codex keeps names that begin with `mcp__` for itself, so that prefix is
/// taken off. Where the rest is still reserved, or is the name of another tool,
/// it is altered; the result is the same for the same set of names.
fn codex_names(names: &[&str]) -> Vec<String> {
    let short = |name: &str| name.strip_prefix(MCP_PREFIX).unwrap_or(name).to_string();
    let reserved = |s: &str| s == MCP || s.starts_with(MCP_PREFIX);
    let keeps = |name: &str| {
        let s = short(name);
        !reserved(&s) && (s == name || !names.contains(&s.as_str()))
    };
    let mut taken: HashSet<String> = names
        .iter()
        .copied()
        .filter(|n| keeps(n))
        .map(short)
        .collect();
    names
        .iter()
        .map(|name| {
            let s = short(name);
            if keeps(name) {
                return s;
            }
            let base = if reserved(&s) {
                format!("server_{s}")
            } else {
                s
            };
            let mut candidate = base.clone();
            let mut n = 2;
            while !taken.insert(candidate.clone()) {
                candidate = format!("{base}_{n}");
                n += 1;
            }
            candidate
        })
        .collect()
}

fn check_name(name: &str, max: usize) -> Result<(), String> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err("its name may have only letters, digits, \"_\" and \"-\"".into());
    }
    if name.len() > max {
        return Err(format!("its name is longer than {max} characters"));
    }
    Ok(())
}

/// The description the program gets. The tool's own stays as it is, because
/// the other backends use it.
fn describe(spec: &ToolSpec) -> String {
    let lead = if ABOUT_AGENTS.contains(&spec.name.as_str()) {
        "About agent-cli agents, not your own sub-agents."
    } else {
        "Run by agent-cli."
    };
    format!("{lead} {}", spec.description)
}

/// The schema as an object schema, which both programs insist on. One of an
/// `[mcp]` server may lack the type.
fn object_schema(schema: &Value) -> Value {
    let mut map = schema.as_object().cloned().unwrap_or_default();
    map.insert("type".into(), json!("object"));
    Value::Object(map)
}

/// `arguments` of a call; none given means an empty object.
fn arguments(params: &Value) -> Result<Value, String> {
    match params.get("arguments") {
        None | Some(Value::Null) => Ok(json!({})),
        Some(args) if args.is_object() => Ok(args.clone()),
        Some(_) => Err("not run: the arguments are not a JSON object".into()),
    }
}

/// An id a request can be answered by: a string or a number.
fn id_of(object: &Value, key: &str) -> Option<Value> {
    object
        .get(key)
        .filter(|id| id.is_string() || id.is_number())
        .cloned()
}

/// The MCP version to speak: the one asked for if it is known here, otherwise
/// the newest known, which the client may decline. What this server uses of
/// the protocol is the same in all of them.
fn negotiate(asked: Option<&Value>) -> &'static str {
    const KNOWN: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
    KNOWN
        .iter()
        .copied()
        .find(|v| asked.and_then(Value::as_str) == Some(*v))
        .unwrap_or(KNOWN[0])
}

fn mcp_result(text: &str, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

fn rpc_result(request_id: &Value, rpc_id: &Value, result: Value) -> String {
    mcp_answer(
        request_id,
        json!({ "jsonrpc": "2.0", "id": rpc_id, "result": result }),
    )
}

fn rpc_error(request_id: &Value, rpc_id: &Value, code: i64, message: &str) -> String {
    mcp_answer(
        request_id,
        json!({ "jsonrpc": "2.0", "id": rpc_id, "error": { "code": code, "message": message } }),
    )
}

/// The answer to a message that expects no result.
fn acknowledge(request_id: &Value) -> String {
    mcp_answer(request_id, json!({ "jsonrpc": "2.0", "result": {} }))
}

fn mcp_answer(request_id: &Value, message: Value) -> String {
    one_line(json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": { "mcp_response": message },
        },
    }))
}

fn control_error(request_id: &Value, why: &str) -> String {
    one_line(json!({
        "type": "control_response",
        "response": { "subtype": "error", "request_id": request_id, "error": why },
    }))
}

/// U+2028 and U+2029 may stand in JSON as they are, but JavaScript counts them
/// as line ends, and the reader splits its input into lines.
fn one_line(v: Value) -> String {
    v.to_string()
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

#[cfg(test)]
#[path = "../../tests/unit/ai/hosted.rs"]
mod tests;
