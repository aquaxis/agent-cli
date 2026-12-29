use super::*;

fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: format!("Does {name}."),
        schema: json!({ "type": "object", "properties": { "text": { "type": "string" } } }),
    }
}

fn specs(names: &[&str]) -> Vec<ToolSpec> {
    names.iter().map(|n| spec(n)).collect()
}

fn key(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

const EXISTING: &[&str] = &[
    "stop_agent",
    "bash",
    "send_to",
    "mcp__gh__issue",
    "list_agents",
    "read",
    "websearch",
    "mcp__db__query",
];

fn select(program: Program, names: &[&str]) -> (Offer, Vec<String>) {
    Offer::select(program, Some(&key(names)), true, &specs(EXISTING))
}

fn names(offer: &Offer) -> Vec<&str> {
    offer.names().collect()
}

fn claude() -> Offer {
    select(Program::ClaudeCode, &["send_to", "mcp"]).0
}

fn parse(line: &str) -> Value {
    assert!(!line.contains('\n'), "one line: {line}");
    serde_json::from_str(line).unwrap()
}

/// The MCP message as Claude Code wraps it.
fn wrapped(message: Value) -> Value {
    json!({ "type": "control_request", "request_id": "R", "request": {
        "subtype": "mcp_message", "server_name": "agent-cli", "message": message } })
}

/// The control response to a line that is answered at once.
fn answered(line: &Value) -> Value {
    match claude().claude_line(line) {
        Some(Control::Answer(a)) => parse(&a),
        other => panic!("expected an answer, got {other:?}"),
    }
}

/// The MCP message in the answer to an MCP message.
fn mcp(message: Value) -> Value {
    let a = answered(&wrapped(message));
    assert_eq!(a["type"], "control_response");
    assert_eq!(a["response"]["subtype"], "success");
    assert_eq!(a["response"]["request_id"], "R");
    a["response"]["response"]["mcp_response"].clone()
}

fn call(offer: &Offer, params: Value) -> PendingCall {
    let line = wrapped(json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": params }));
    match offer.claude_line(&line) {
        Some(Control::Call(c)) => c,
        other => panic!("expected a call, got {other:?}"),
    }
}

// --- selection -----------------------------------------------------------

#[test]
fn the_default_applies_only_where_the_caller_says_so() {
    let all = specs(EXISTING);
    let (offer, notices) = Offer::select(Program::Codex, None, true, &all);
    assert_eq!(names(&offer), ["list_agents", "send_to", "stop_agent"]);
    assert!(notices.is_empty());
    let (offer, notices) = Offer::select(Program::Codex, None, false, &all);
    assert!(offer.is_empty() && notices.is_empty());
    // A list that is written out counts in both cases.
    let bash = key(&["bash"]);
    let (offer, _) = Offer::select(Program::ClaudeCode, Some(&bash), false, &all);
    assert_eq!(names(&offer), ["bash"]);
}

/// The sample shows the default, which is defined here only.
#[test]
fn the_sample_configuration_shows_the_default() {
    let shown: Vec<&str> = crate::config::tests::tests_default_config()
        .lines()
        .filter(|l| l.starts_with("# agent_tools"))
        .filter_map(|l| l.split_once("= ").map(|(_, list)| list))
        .collect();
    let default = format!("{:?}", DEFAULT_AGENT_TOOLS);
    assert_eq!(shown, [default.as_str(), default.as_str()]);
}

#[test]
fn a_default_tool_that_does_not_exist_is_no_notice() {
    let (offer, notices) = Offer::select(
        Program::ClaudeCode,
        None,
        true,
        &specs(&["bash", "send_to"]),
    );
    assert_eq!(names(&offer), ["send_to"]);
    assert!(notices.is_empty());
}

#[test]
fn names_groups_and_the_empty_list() {
    for program in [Program::ClaudeCode, Program::Codex] {
        let (offer, notices) = select(program, &[]);
        assert!(offer.is_empty() && notices.is_empty());
        let (offer, _) = select(program, &["mcp"]);
        assert_eq!(names(&offer), ["mcp__db__query", "mcp__gh__issue"]);
        let (offer, notices) = select(program, &["mcp__gh__issue", "read", "mcp", "read"]);
        assert_eq!(names(&offer), ["mcp__db__query", "mcp__gh__issue", "read"]);
        assert!(notices.is_empty());
        let (offer, _) = select(program, &["all"]);
        assert_eq!(names(&offer).len(), EXISTING.len());
    }
}

#[test]
fn unknown_names_are_reported_once_and_the_rest_is_offered() {
    let (offer, notices) = select(
        Program::ClaudeCode,
        &["send_too", "send_to", "send_too", "spawn"],
    );
    assert_eq!(names(&offer), ["send_to"]);
    assert_eq!(notices.len(), 2);
    assert!(notices[0].starts_with("[provider.claude-cli] agent_tools: \"send_too\""));
    assert!(notices[1].contains("\"spawn\""));

    let mcp_only = key(&["mcp"]);
    let (_, notices) = Offer::select(Program::Codex, Some(&mcp_only), true, &specs(&["send_to"]));
    assert!(notices[0].contains("no tools of [mcp] servers"));
}

/// Only what an `[mcp]` server may still bring waits for the first request; a
/// name that merely begins alike is wrong at the start already.
#[test]
fn with_servers_only_the_names_of_their_tools_wait() {
    let listed = key(&["mcp", "mcp__gh__issue", "mcpfoo", "mcp_gh_issue", "send_to"]);
    let server = "[[mcp.servers]]\nname = \"gh\"\ncommand = \"x\"";
    for (config, waiting) in [(server, 2), ("", 0)] {
        let cfg: Config =
            toml::from_str(&format!("[provider]\nkind = \"codex-cli\"\n{config}")).unwrap();
        let (names, tools) = known_at_start(&listed, &cfg);
        assert_eq!(names, listed[waiting..]);
        let (_, notices) = Offer::select(Program::Codex, Some(&names), true, &tools);
        let wrong: Vec<&String> = names.iter().filter(|n| *n != "send_to").collect();
        assert_eq!(notices.len(), wrong.len(), "{notices:?}");
        for (notice, name) in notices.iter().zip(wrong) {
            assert!(notice.contains(&format!("\"{name}\"")), "{notice}");
        }
    }
}

#[test]
fn no_tools_at_all_offers_nothing_silently() {
    for list in [None, Some(key(&["all", "send_to"]))] {
        let (offer, notices) = Offer::select(Program::Codex, list.as_deref(), true, &[]);
        assert!(offer.is_empty() && notices.is_empty());
    }
}

// --- names ---------------------------------------------------------------

#[test]
fn codex_names_lose_the_reserved_prefix_and_map_back() {
    let (offer, _) = select(Program::Codex, &["all"]);
    assert_eq!(offer.local_name("gh__issue"), Some("mcp__gh__issue"));
    assert_eq!(offer.local_name("send_to"), Some("send_to"));
    assert_eq!(offer.local_name("mcp__gh__issue"), None);
    // Claude Code gets agent-cli's names.
    let (offer, _) = select(Program::ClaudeCode, &["all"]);
    assert_eq!(offer.local_name("mcp__gh__issue"), Some("mcp__gh__issue"));
    assert_eq!(offer.local_name("gh__issue"), None);
}

#[test]
fn codex_names_never_collide_and_are_never_reserved() {
    let tools = [
        "a__b",
        "a__b_2",
        "mcp__a__b",
        "mcp__a__b_2",
        "mcp__mcp__x",
        "mcp__mcp",
        "mcp__server_mcp__x",
        "mcp",
    ];
    let all = key(&["all"]);
    let (offer, notices) = Offer::select(Program::Codex, Some(&all), true, &specs(&tools));
    assert!(notices.is_empty(), "{notices:?}");
    let wires: HashSet<&str> = offer.tools.iter().map(|t| t.wire.as_str()).collect();
    assert_eq!(wires.len(), tools.len(), "{wires:?}");
    for t in &offer.tools {
        assert!(
            t.wire != "mcp" && !t.wire.starts_with("mcp__"),
            "{}",
            t.wire
        );
        assert_eq!(offer.local_name(&t.wire), Some(t.name.as_str()));
    }
    // A tool that needs no change keeps its name.
    assert_eq!(offer.local_name("a__b"), Some("a__b"));
    assert_eq!(
        offer.local_name("server_mcp__x"),
        Some("mcp__server_mcp__x")
    );

    // The order in which the tools arrive has no influence.
    let mut reversed = specs(&tools);
    reversed.reverse();
    let (again, _) = Offer::select(Program::Codex, Some(&all), true, &reversed);
    assert_eq!(again.fingerprint(), offer.fingerprint());
}

#[test]
fn names_a_program_would_refuse_are_left_out_with_a_notice() {
    let fits_codex = format!("mcp__{}", "a".repeat(128));
    let too_long = format!("mcp__{}", "b".repeat(129));
    let fits_claude = "c".repeat(112);
    let list = specs(&[&fits_codex, &too_long, &fits_claude, "検索", "x.y", "ok-1"]);
    let all = key(&["all"]);

    let (offer, notices) = Offer::select(Program::Codex, Some(&all), true, &list);
    assert_eq!(names(&offer), [&fits_claude, &fits_codex, "ok-1"]);
    assert_eq!(notices.len(), 3);
    assert!(notices.iter().any(|n| n.contains("longer than 128")));
    assert!(notices.iter().any(|n| n.contains("\"検索\"")));
    assert!(notices[0].starts_with("[provider.codex-cli] agent_tools: "));

    // With `mcp__agent-cli__` before it, 112 characters are left.
    let (offer, notices) = Offer::select(Program::ClaudeCode, Some(&all), true, &list);
    assert_eq!(names(&offer), [&fits_claude, "ok-1"]);
    assert_eq!(notices.len(), 4);
    assert!(notices.iter().any(|n| n.contains("longer than 112")));
}

// --- descriptions, schemas, notices, fingerprint -------------------------

#[test]
fn descriptions_say_whose_agents_are_meant() {
    let (offer, _) = select(Program::Codex, &["send_to", "bash"]);
    let text = |n: &str| {
        let t = offer.tools.iter().find(|t| t.name == n).unwrap();
        t.description.clone()
    };
    assert_eq!(
        text("send_to"),
        "About agent-cli agents, not your own sub-agents. Does send_to."
    );
    assert_eq!(text("bash"), "Run by agent-cli. Does bash.");
}

#[test]
fn every_schema_is_an_object_schema() {
    assert_eq!(object_schema(&Value::Null), json!({ "type": "object" }));
    assert_eq!(
        object_schema(&json!({ "properties": {} })),
        json!({ "type": "object", "properties": {} })
    );
    let whole = json!({ "type": "object", "required": ["a"] });
    assert_eq!(object_schema(&whole), whole);
}

#[test]
fn tools_outside_the_sandbox_are_named() {
    let (offer, _) = select(Program::Codex, &["all"]);
    for sandbox in ["read-only", "workspace-write"] {
        let notice = offer.sandbox_notice(sandbox).unwrap();
        assert!(notice.contains(" runs bash, read itself"), "{notice}");
        assert!(notice.contains(sandbox));
    }
    assert_eq!(offer.sandbox_notice("danger-full-access"), None);
    let (offer, _) = select(Program::Codex, &["send_to", "mcp", "websearch"]);
    assert_eq!(offer.sandbox_notice("read-only"), None);
    let (offer, _) = select(Program::ClaudeCode, &["all"]);
    assert_eq!(offer.sandbox_notice("read-only"), None);
}

#[test]
fn the_fingerprint_changes_with_the_offer_only() {
    let base = select(Program::Codex, &["send_to", "bash"]).0;
    let same = select(Program::Codex, &["bash", "send_to", "bash"]).0;
    assert_eq!(base.fingerprint(), same.fingerprint());
    let fewer = select(Program::Codex, &["send_to"]).0;
    assert_ne!(base.fingerprint(), fewer.fingerprint());

    let print = |s: ToolSpec| {
        let all = key(&["all"]);
        Offer::select(Program::Codex, Some(&all), true, &[s])
            .0
            .fingerprint()
    };
    let mut described = spec("send_to");
    described.description.push('!');
    let mut shaped = spec("send_to");
    shaped.schema["required"] = json!(["text"]);
    assert_ne!(print(spec("send_to")), print(described));
    assert_ne!(print(spec("send_to")), print(shaped));
}

// --- Codex ---------------------------------------------------------------

#[test]
fn dynamic_tools_are_one_namespace() {
    let (offer, _) = select(Program::Codex, &["mcp__gh__issue"]);
    assert_eq!(
        offer.dynamic_tools().unwrap(),
        json!([{
            "type": "namespace",
            "name": "agent_cli",
            "description": ABOUT,
            "tools": [{
                "type": "function",
                "name": "gh__issue",
                "description": "Run by agent-cli. Does mcp__gh__issue.",
                "inputSchema": {
                    "type": "object", "properties": { "text": { "type": "string" } } },
            }],
        }])
    );
    assert_eq!(select(Program::Codex, &[]).0.dynamic_tools(), None);
}

fn codex_params(tool: &str, args: Value) -> Value {
    json!({ "threadId": "T", "turnId": "U", "callId": "c1",
            "namespace": "agent_cli", "tool": tool, "arguments": args })
}

#[test]
fn a_codex_call_becomes_a_tool_request() {
    let (offer, _) = select(Program::Codex, &["all"]);
    let args = json!({ "peer": "太郎", "text": "彼は\"はい\"と言った\n\\ 'x'" });
    assert_eq!(
        offer.codex_call(&codex_params("gh__issue", args.clone()), "T", "U"),
        Ok(ToolRequest {
            name: "mcp__gh__issue".into(),
            args
        })
    );
    let none = offer.codex_call(&codex_params("bash", Value::Null), "T", "U");
    assert_eq!(none.unwrap().args, json!({}));
}

#[test]
fn a_codex_call_that_does_not_fit_is_answered_not_run() {
    let (offer, _) = select(Program::Codex, &["send_to"]);
    let good = codex_params("send_to", json!({}));
    let without = |k: &str| {
        let mut p = good.clone();
        p.as_object_mut().unwrap().remove(k);
        p
    };
    let mut foreign = good.clone();
    foreign["namespace"] = json!("other");
    for (params, thread, turn, why) in [
        (good.clone(), "T2", "U", "running turn"),
        (good.clone(), "T", "U2", "running turn"),
        (without("turnId"), "T", "U", "running turn"),
        (without("tool"), "T", "U", "names no tool"),
        (without("namespace"), "T", "U", "no tool \"send_to\""),
        (foreign, "T", "U", "no tool \"send_to\""),
        // It exists, but was not offered.
        (
            codex_params("bash", json!({})),
            "T",
            "U",
            "no tool \"bash\"",
        ),
        (codex_params("send_to", json!("x")), "T", "U", "JSON object"),
        (Value::Null, "T", "U", "running turn"),
    ] {
        let answer = offer.codex_call(&params, thread, turn).unwrap_err();
        assert_eq!(answer["success"], false);
        let text = answer["contentItems"][0]["text"].as_str().unwrap();
        assert!(text.contains(why), "{text}");
    }
}

#[test]
fn a_codex_result_carries_text_and_success() {
    assert_eq!(
        codex_result("届いた \"ok\"", false),
        json!({ "contentItems": [{ "type": "inputText", "text": "届いた \"ok\"" }],
                "success": true })
    );
    assert_eq!(codex_result("no", true)["success"], false);
}

// --- Claude Code ---------------------------------------------------------

#[test]
fn the_mcp_config_names_an_sdk_server() {
    assert_eq!(
        parse(&claude().mcp_config().unwrap()),
        json!({ "mcpServers": { "agent-cli": {
            "type": "sdk", "name": "agent-cli", "alwaysLoad": true } } })
    );
    assert_eq!(select(Program::ClaudeCode, &[]).0.mcp_config(), None);
    assert_eq!(CLAUDE_PREFIX, format!("mcp__{MCP_SERVER}__"));
    assert_eq!(CLAUDE_ALLOW_RULE, format!("{CLAUDE_PREFIX}*"));
}

#[test]
fn other_lines_are_left_to_the_parser() {
    for line in [
        json!({ "type": "assistant" }),
        json!({ "type": "control_response" }),
        json!({}),
        json!("text"),
    ] {
        assert!(claude().claude_line(&line).is_none());
    }
}

#[test]
fn initialize_settles_on_a_version() {
    for (asked, spoken) in [
        (json!("2025-06-18"), "2025-06-18"),
        (json!("2024-11-05"), "2024-11-05"),
        (json!("2099-01-01"), "2025-11-25"),
        (Value::Null, "2025-11-25"),
    ] {
        let a = mcp(
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": asked, "capabilities": {},
            "clientInfo": { "name": "claude-code", "version": "2" } } }),
        );
        assert_eq!(a["id"], 0);
        assert_eq!(a["result"]["protocolVersion"], spoken);
        assert_eq!(a["result"]["capabilities"], json!({ "tools": {} }));
        assert_eq!(a["result"]["serverInfo"]["name"], "agent-cli");
    }
}

#[test]
fn tools_list_and_ping() {
    let a = mcp(json!({ "jsonrpc": "2.0", "id": "one", "method": "tools/list" }));
    assert_eq!(a["id"], "one");
    let tools = a["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3);
    assert_eq!(tools[0]["name"], "mcp__db__query");
    assert_eq!(tools[2]["name"], "send_to");
    assert_eq!(tools[2]["inputSchema"]["type"], "object");
    assert!(tools[2]["description"]
        .as_str()
        .unwrap()
        .contains("agent-cli agents"));
    let a = mcp(json!({ "jsonrpc": "2.0", "id": 5, "method": "ping" }));
    assert_eq!(a, json!({ "jsonrpc": "2.0", "id": 5, "result": {} }));
}

#[test]
fn a_call_is_run_and_answered_later() {
    let args = json!({ "peer": "太郎", "text": "\"引用\" 'x' \\ \n次の行\u{2028}" });
    let c = call(&claude(), json!({ "name": "send_to", "arguments": args }));
    assert_eq!(
        c.tool,
        ToolRequest {
            name: "send_to".into(),
            args
        }
    );
    let text = "届いた: \"はい\"\n二行目\u{2028}\u{2029}終";
    let line = c.answer(text, false);
    assert!(!line.contains(['\u{2028}', '\u{2029}']));
    assert_eq!(
        parse(&line),
        json!({ "type": "control_response", "response": {
            "subtype": "success", "request_id": "R", "response": { "mcp_response": {
                "jsonrpc": "2.0", "id": 2, "result": {
                    "content": [{ "type": "text", "text": text }], "isError": false } } } } })
    );
    // Without arguments the tool gets an empty object.
    let c = call(&claude(), json!({ "name": "mcp__gh__issue" }));
    assert_eq!(c.tool.args, json!({}));
    let a = parse(&c.answer("拒否", true));
    assert_eq!(
        a["response"]["response"]["mcp_response"]["result"]["isError"],
        true
    );
}

#[test]
fn large_results_arrive_whole() {
    let text = "日本語\"\n".repeat(400_000);
    let c = call(&claude(), json!({ "name": "send_to" }));
    let a = parse(&c.answer(&text, false));
    let content = &a["response"]["response"]["mcp_response"]["result"]["content"];
    assert!(content[0]["text"] == text.as_str());
    assert!(codex_result(&text, false)["contentItems"][0]["text"] == text.as_str());
}

#[test]
fn bad_calls_are_answered_not_run() {
    for (params, why) in [
        (json!({ "name": "bash" }), "no tool \"bash\""),
        (
            json!({ "name": "send_to", "arguments": [1] }),
            "JSON object",
        ),
    ] {
        let a = mcp(json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": params }));
        assert_eq!(a["result"]["isError"], true);
        let text = a["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(why), "{text}");
    }
    let a = mcp(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call" }));
    assert_eq!(a["error"]["code"], -32602);
}

#[test]
fn notifications_are_acknowledged_and_unknown_methods_refused() {
    for method in ["notifications/initialized", "tools/call"] {
        // A call without an id could not be answered, so it is not run.
        let a = mcp(json!({
            "jsonrpc": "2.0", "method": method, "params": { "name": "send_to" } }));
        assert_eq!(a, json!({ "jsonrpc": "2.0", "result": {} }));
    }
    let a = mcp(json!({ "jsonrpc": "2.0", "id": 9, "method": "resources/list" }));
    assert_eq!(
        (a["id"].clone(), a["error"]["code"].clone()),
        (json!(9), json!(-32601))
    );
    // An answer to a request nobody sent.
    let a = mcp(json!({ "jsonrpc": "2.0", "id": 9, "result": {} }));
    assert_eq!(a, json!({ "jsonrpc": "2.0", "result": {} }));
}

#[test]
fn malformed_messages_get_an_error() {
    for message in [
        json!({}),
        json!({ "id": 1 }),
        json!({ "id": null, "method": "ping" }),
        json!({ "id": {}, "method": "tools/call", "params": { "name": "send_to" } }),
    ] {
        assert_eq!(mcp(message)["error"]["code"], -32600);
    }
    for request in [
        Value::Null,
        json!({ "subtype": "can_use_tool", "tool_name": "Bash" }),
        json!({ "subtype": "mcp_message", "message": { "id": 1, "method": "ping" } }),
        json!({ "subtype": "mcp_message", "server_name": "agent-cli" }),
        json!({ "subtype": "mcp_message", "server_name": "agent-cli", "message": [] }),
        json!({ "subtype": "mcp_message", "server_name": "その他",
                "message": { "id": 1, "method": "ping" } }),
    ] {
        let a = answered(&json!({
            "type": "control_request", "request_id": "R", "request": request }));
        assert_eq!(a["response"]["subtype"], "error");
        assert_eq!(a["response"]["request_id"], "R");
        assert!(!a["response"]["error"].as_str().unwrap().is_empty());
    }
    for line in [
        json!({ "type": "control_request", "request": { "subtype": "x" } }),
        json!({ "type": "control_cancel_request" }),
    ] {
        let c = claude().claude_line(&line);
        assert!(matches!(c, Some(Control::Unanswerable)), "{c:?}");
    }
}

#[test]
fn a_cancelled_call_is_found_by_either_id() {
    let waiting = call(&claude(), json!({ "name": "send_to" }));

    let line = json!({ "type": "control_cancel_request", "request_id": "R" });
    match claude().claude_line(&line) {
        Some(Control::Cancel { call, answer }) => {
            assert!(waiting.is(&call) && answer.is_none());
        }
        other => panic!("{other:?}"),
    }

    let cancelled = |id: Value| {
        wrapped(
            json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                        "params": { "requestId": id, "reason": "x" } }),
        )
    };
    match claude().claude_line(&cancelled(json!(2))) {
        Some(Control::Cancel { call, answer }) => {
            assert!(waiting.is(&call));
            assert_eq!(parse(&answer.unwrap())["response"]["subtype"], "success");
        }
        other => panic!("{other:?}"),
    }
    // Another call, and the same digits in the other kind of id.
    for id in [json!(3), json!("2"), json!("R")] {
        match claude().claude_line(&cancelled(id)) {
            Some(Control::Cancel { call, .. }) => assert!(!waiting.is(&call)),
            other => panic!("{other:?}"),
        }
    }
    // Without an id there is nothing to cancel.
    assert!(matches!(
        claude().claude_line(&cancelled(Value::Null)),
        Some(Control::Answer(_))
    ));
}
