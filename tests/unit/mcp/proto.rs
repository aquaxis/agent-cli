use super::*;

#[test]
fn tool_name_mangling_and_sanitize() {
    assert_eq!(mcp_tool_name("fs", "read_file"), "mcp__fs__read_file");
    assert_eq!(
        mcp_tool_name("my server.v2", "do it"),
        "mcp__my_server_v2__do_it"
    );
    assert_eq!(sanitize_token("a.b-c"), "a_b_c");
    assert_eq!(sanitize_token(""), "_");
    assert_eq!(sanitize_token("!!!"), "___");
}

#[test]
fn jsonrpc_request_shape() {
    let r = jsonrpc_request(1, "tools/list", &json!({}));
    assert_eq!(r["jsonrpc"], "2.0");
    assert_eq!(r["id"], 1);
    assert_eq!(r["method"], "tools/list");
    assert_eq!(r["params"], json!({}));

    let n = jsonrpc_notification("notifications/initialized", &json!({}));
    assert_eq!(n["jsonrpc"], "2.0");
    assert!(n.get("id").is_none());
    assert_eq!(n["method"], "notifications/initialized");
}

#[test]
fn parse_reply_result_and_error() {
    let (id, payload) =
        parse_jsonrpc_reply(r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#).unwrap();
    assert_eq!(id, Some(1));
    assert_eq!(payload.unwrap(), json!({"tools":[]}));

    let (id, payload) =
        parse_jsonrpc_reply(r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"x"}}"#)
            .unwrap();
    assert_eq!(id, Some(2));
    assert_eq!(payload.unwrap_err(), "x (code -32601)");

    // A server notification (no id / result) is a no-op reply.
    let (id, payload) =
        parse_jsonrpc_reply(r#"{"jsonrpc":"2.0","method":"notifications/message"}"#).unwrap();
    assert_eq!(id, None);
    assert_eq!(payload.unwrap(), Value::Null);

    // Malformed JSON is an error, not a panic.
    assert!(parse_jsonrpc_reply("not json").is_err());
}

#[test]
fn tools_list_extraction() {
    let result = json!({
        "tools": [
            {"name": "t1", "description": "d1", "inputSchema": {"type": "object"}},
            {"name": "", "description": "skip me"},
            {"name": "t2"}
        ]
    });
    let defs = parse_tools_list(&result);
    assert_eq!(defs.len(), 2);
    assert_eq!(defs[0].name, "t1");
    assert_eq!(defs[0].description, "d1");
    assert_eq!(defs[1].name, "t2");
    assert_eq!(defs[1].description, "");
    assert_eq!(defs[1].input_schema, json!({"type": "object"}));
}

#[test]
fn sse_frames_parse_and_select_by_id() {
    // Frames as SseAccumulator would yield them (data: prefixes stripped).
    let frames = vec![
        r#"{"jsonrpc":"2.0","method":"notifications/message","params":{}}"#.to_string(),
        "not json - keepalive".to_string(),
        r#"{"jsonrpc":"2.0","id":7,"result":{"ok":true}}"#.to_string(),
    ];
    let msgs = sse_frames_to_messages(&frames);
    assert_eq!(msgs.len(), 2, "non-JSON frame is skipped");

    // The reply with the matching id is selected past the interim notification.
    let sel = select_reply_by_id(&msgs, 7).expect("reply present");
    assert_eq!(sel.unwrap(), json!({"ok": true}));

    // An error reply maps to Err; a missing id is None.
    let errs = sse_frames_to_messages(&[
        r#"{"jsonrpc":"2.0","id":8,"error":{"code":-32000,"message":"nope"}}"#.to_string(),
    ]);
    assert_eq!(
        select_reply_by_id(&errs, 8).unwrap().unwrap_err(),
        "nope (code -32000)"
    );
    assert!(select_reply_by_id(&errs, 999).is_none());
}

#[test]
fn http_headers_assembly() {
    let statics = vec![("X-Example".to_string(), "1".to_string())];
    let h = http_request_headers(&statics, Some("tok"), Some("sess-1"), Some("2024-11-05"));
    assert!(h.contains(&("Content-Type".into(), "application/json".into())));
    assert!(h.contains(&(
        "Accept".into(),
        "application/json, text/event-stream".into()
    )));
    assert!(h.contains(&("X-Example".into(), "1".into())));
    assert!(h.contains(&("Authorization".into(), "Bearer tok".into())));
    assert!(h.contains(&("Mcp-Session-Id".into(), "sess-1".into())));
    assert!(h.contains(&("MCP-Protocol-Version".into(), "2024-11-05".into())));

    // Optionals omitted when None.
    let h2 = http_request_headers(&[], None, None, None);
    assert_eq!(h2.len(), 2);
    assert!(!h2.iter().any(|(k, _)| k == "Authorization"));
}

#[test]
fn tool_result_flattening() {
    let ok = flatten_tool_result(&json!({
        "content": [{"type": "text", "text": "hi"}, {"type": "text", "text": "there"}]
    }));
    assert!(ok.ok);
    assert_eq!(ok.content, "hi\nthere");

    let err = flatten_tool_result(&json!({
        "isError": true,
        "content": [{"type": "text", "text": "boom"}]
    }));
    assert!(!err.ok);
    assert_eq!(err.content, "boom");

    let nontext = flatten_tool_result(&json!({
        "content": [{"type": "image", "data": "…"}]
    }));
    assert!(nontext.ok);
    assert_eq!(nontext.content, "[image content]");

    let empty_err = flatten_tool_result(&json!({"isError": true}));
    assert!(!empty_err.ok);
    assert_eq!(empty_err.content, "tool reported an error");
}
