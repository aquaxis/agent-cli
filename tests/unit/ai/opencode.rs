use super::*;

impl CloudRequest {
    /// Look up a header value by (lowercase) name.
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Provider built from a TOML fragment, without touching the environment.
/// `api_key` is set directly so cloud-mode requests can be asserted without
/// depending on a process-wide variable.
fn provider(toml_src: &str) -> OpenCodeProvider {
    let cfg: Config = toml::from_str(toml_src).unwrap();
    OpenCodeProvider::from_config(&cfg, &ConfigSource::default()).unwrap()
}

fn cloud_provider(toml_src: &str) -> OpenCodeProvider {
    let mut p = provider(toml_src);
    p.api_key = Some("test-key".to_string());
    p
}

const GO_CONFIG: &str = r#"
[provider]
kind = "opencode"

[provider.opencode]
base_url = "https://opencode.ai/zen/go/v1"
model    = "qwen3.8-max"
"#;

fn user_msg(text: &str) -> Message {
    Message::User {
        content: text.to_string(),
    }
}

#[test]
fn cloud_openai_request_carries_session_and_user_agent() {
    let p = cloud_provider(GO_CONFIG);
    let req = p.build_cloud_request(CloudApi::OpenAi, &[user_msg("hi")], &[]);
    assert_eq!(req.url, "https://opencode.ai/zen/go/v1/chat/completions");
    assert_eq!(
        req.header("x-opencode-session"),
        Some(p.session_id.as_str())
    );
    assert_eq!(
        req.header("user-agent"),
        Some(format!("agent-cli/{}", env!("CARGO_PKG_VERSION")).as_str())
    );
    // Unchanged from before the session header was added.
    assert_eq!(req.header("content-type"), Some("application/json"));
    assert_eq!(req.header("authorization"), Some("Bearer test-key"));
    assert_eq!(req.header("x-api-key"), None);
    assert_eq!(req.header("anthropic-version"), None);
    assert_eq!(req.body["model"], json!("qwen3.8-max"));
    assert_eq!(req.body["stream"], json!(true));
}

#[test]
fn cloud_anthropic_request_carries_session_and_user_agent() {
    let p = cloud_provider(GO_CONFIG);
    let req = p.build_cloud_request(CloudApi::Anthropic, &[user_msg("hi")], &[]);
    assert_eq!(req.url, "https://opencode.ai/zen/go/v1/messages");
    assert_eq!(
        req.header("x-opencode-session"),
        Some(p.session_id.as_str())
    );
    assert_eq!(
        req.header("user-agent"),
        Some(format!("agent-cli/{}", env!("CARGO_PKG_VERSION")).as_str())
    );
    // Unchanged: both auth headers and the version, for gateway compatibility.
    assert_eq!(req.header("authorization"), Some("Bearer test-key"));
    assert_eq!(req.header("x-api-key"), Some("test-key"));
    assert_eq!(req.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(req.body["max_tokens"], json!(32_000));
}

#[test]
fn session_id_is_stable_across_requests_and_unique_per_provider() {
    let p = cloud_provider(GO_CONFIG);
    let a = p.build_cloud_request(CloudApi::OpenAi, &[user_msg("one")], &[]);
    let b = p.build_cloud_request(CloudApi::Anthropic, &[user_msg("two")], &[]);
    assert_eq!(
        a.header("x-opencode-session"),
        b.header("x-opencode-session")
    );

    let other = cloud_provider(GO_CONFIG);
    assert_ne!(
        p.session_id, other.session_id,
        "two agents must not share a session id"
    );
    assert!(p.session_id.starts_with("ses_"));
}

#[test]
fn configured_session_id_is_used_verbatim() {
    let p = cloud_provider(
        r#"
[provider]
kind = "opencode"

[provider.opencode]
base_url   = "https://opencode.ai/zen/go/v1"
session_id = "ses_pinned_by_user"
"#,
    );
    let req = p.build_cloud_request(CloudApi::OpenAi, &[user_msg("hi")], &[]);
    assert_eq!(req.header("x-opencode-session"), Some("ses_pinned_by_user"));
}

#[test]
fn keyless_provider_sends_no_authorization() {
    // No `api_key_env` => local mode; the cloud builder is never reached,
    // but if it were it must not invent an auth header.
    let p = provider("[provider]\nkind = \"opencode\"\n\n[provider.opencode]\n");
    let req = p.build_cloud_request(CloudApi::OpenAi, &[user_msg("hi")], &[]);
    assert_eq!(req.header("authorization"), None);
    assert!(p.api_key.is_none(), "no api_key_env resolves to local mode");
}

/// Accept one HTTP request on an ephemeral port, return its header block,
/// and answer with an empty JSON body. Used to observe what actually goes
/// on the wire, which is the only way to prove a *negative* about the local
/// handshake (it must send neither new header).
fn capture_one_request(listener: std::net::TcpListener) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap_or(0);
        let raw = String::from_utf8_lossy(&buf[..n]).to_string();
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}",
        );
        let _ = stream.flush();
        raw
    })
}

#[tokio::test]
async fn local_request_sends_neither_session_header_nor_agent_cli_user_agent() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = capture_one_request(listener);

    let p = provider(&format!(
        "[provider]\nkind = \"opencode\"\n\n[provider.opencode]\nbase_url = \"http://127.0.0.1:{port}\"\n"
    ));
    // Local handshake: `POST /session` is the first request. The canned
    // reply is not a valid session, so the call fails afterwards — the
    // headers of that first request are what this test is about.
    let _ = p.complete_stream(&[user_msg("hi")], &[]).await;

    let raw = captured.join().unwrap().to_ascii_lowercase();
    assert!(
        raw.starts_with("post /session"),
        "unexpected request: {raw}"
    );
    assert!(
        !raw.contains("x-opencode-session"),
        "local mode must not send the gateway session header: {raw}"
    );
    assert!(
        !raw.contains("agent-cli/"),
        "local mode keeps the default user agent: {raw}"
    );
}

#[tokio::test]
async fn cloud_request_puts_the_session_header_on_the_wire() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = capture_one_request(listener);

    let p = cloud_provider(&format!(
        "[provider]\nkind = \"opencode\"\n\n[provider.opencode]\nbase_url = \"http://127.0.0.1:{port}/v1\"\n"
    ));
    let expected = p.session_id.clone();
    let _ = p.complete_stream(&[user_msg("hi")], &[]).await;

    let raw = captured.join().unwrap();
    let lower = raw.to_ascii_lowercase();
    assert!(
        lower.starts_with("post /v1/chat/completions"),
        "unexpected request: {raw}"
    );
    assert!(
        lower.contains(&format!("x-opencode-session: {expected}")),
        "session header missing from the wire: {raw}"
    );
    assert!(
        lower.contains(&format!(
            "user-agent: agent-cli/{}",
            env!("CARGO_PKG_VERSION")
        )),
        "user agent missing from the wire: {raw}"
    );
}

fn collect_cloud(frames: &[&str]) -> Vec<ProviderEvent> {
    let mut state = OpenAiParseState::default();
    let mut out = Vec::new();
    for f in frames {
        let outcome = handle_opencode_frame(f, &mut state);
        out.extend(outcome.events);
        if outcome.done {
            break;
        }
    }
    out
}

#[test]
fn cloud_parses_text_chunks_then_done() {
    let evs = collect_cloud(&[
        r#"{"choices":[{"delta":{"content":"Hello"}}]}"#,
        r#"{"choices":[{"delta":{"content":", world"}}]}"#,
        "[DONE]",
    ]);
    let mut combined = String::new();
    let mut saw_done = false;
    for ev in evs {
        match ev {
            ProviderEvent::Text { delta } => combined.push_str(&delta),
            ProviderEvent::Done => saw_done = true,
            _ => {}
        }
    }
    assert_eq!(combined, "Hello, world");
    assert!(saw_done);
}

#[test]
fn cloud_parses_streamed_tool_call() {
    let evs = collect_cloud(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"id":"call_1","function":{"name":"shell","arguments":"{\"cmd\":"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"\"ls\"}"}}]}}]}"#,
        r#"{"choices":[{"finish_reason":"tool_calls"}]}"#,
        "[DONE]",
    ]);
    let tool = evs.iter().find_map(|e| {
        if let ProviderEvent::ToolUse { id, name, args } = e {
            Some((id.clone(), name.clone(), args.clone()))
        } else {
            None
        }
    });
    let (id, name, args) = tool.expect("tool_use missing");
    assert_eq!(id, "call_1");
    assert_eq!(name, "shell");
    assert_eq!(args.get("cmd").and_then(|v| v.as_str()), Some("ls"));
}

#[test]
fn cloud_invalid_json_is_silently_skipped() {
    let mut state = OpenAiParseState::default();
    let outcome = handle_opencode_frame("not-json", &mut state);
    assert!(outcome.events.is_empty());
    assert!(!outcome.done);
}

#[test]
fn local_parts_text_and_tool() {
    let parts = json!([
        {"type": "text", "text": "the answer"},
        {"type": "tool", "callID": "t1", "tool": "shell", "state": {"input": {"cmd": "ls"}}},
        {"type": "step-start"}
    ]);
    let evs = parse_local_parts(&parts);
    assert_eq!(evs.len(), 2, "expected text + tool, got {evs:?}");
    match &evs[0] {
        ProviderEvent::Text { delta } => assert_eq!(delta, "the answer"),
        other => panic!("expected Text, got {other:?}"),
    }
    match &evs[1] {
        ProviderEvent::ToolUse { id, name, args } => {
            assert_eq!(id, "t1");
            assert_eq!(name, "shell");
            assert_eq!(args.get("cmd").and_then(|v| v.as_str()), Some("ls"));
        }
        other => panic!("expected ToolUse, got {other:?}"),
    }
}

#[test]
fn local_parts_non_array_is_empty() {
    assert!(parse_local_parts(&Value::Null).is_empty());
    assert!(parse_local_parts(&json!({"type": "text"})).is_empty());
}

#[test]
fn flatten_history_splits_system_and_dialog() {
    let msgs = vec![
        Message::System {
            content: "be terse".into(),
        },
        Message::User {
            content: "hi".into(),
        },
        Message::Assistant {
            content: "hello".into(),
            tool_calls: vec![],
            reasoning_content: None,
        },
    ];
    let (system, prompt) = flatten_history(&msgs);
    assert_eq!(system.as_deref(), Some("be terse"));
    assert!(prompt.contains("User: hi"));
    assert!(prompt.contains("Assistant: hello"));
}

#[test]
fn to_openai_messages_emits_tool_calls_before_tool_result() {
    // The exact invariant DeepSeek (via opencode) enforces: a
    // `role:"tool"` message must be immediately preceded by an
    // `assistant` message carrying a matching `tool_calls[].id`.
    // Regression guard for the HTTP 400
    // "Messages with role 'tool' must be a response to a preceding
    //  message with 'tool_calls'".
    let msgs = vec![
        Message::System {
            content: "sys".into(),
        },
        Message::User {
            content: "do it".into(),
        },
        Message::Assistant {
            content: String::new(), // tool-only turn: no prose
            tool_calls: vec![crate::ai::ToolCall {
                id: "call_abc".into(),
                name: "shell".into(),
                arguments: json!({"cmd": "ls -la"}),
            }],
            reasoning_content: None,
        },
        Message::ToolResult {
            tool_use_id: "call_abc".into(),
            content: "total 0".into(),
            is_error: false,
        },
    ];
    let out = to_openai_messages(&msgs);
    // [system, user, assistant(tool_calls), tool]
    let asst = &out[2];
    assert_eq!(asst["role"], "assistant");
    assert!(asst["content"].is_null(), "tool-only turn ⇒ null content");
    let calls = asst["tool_calls"].as_array().expect("tool_calls array");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["id"], "call_abc");
    assert_eq!(calls[0]["type"], "function");
    assert_eq!(calls[0]["function"]["name"], "shell");
    // OpenAI requires `arguments` as a JSON *string*.
    assert_eq!(
        calls[0]["function"]["arguments"],
        json!(r#"{"cmd":"ls -la"}"#)
    );
    let tool = &out[3];
    assert_eq!(tool["role"], "tool");
    assert_eq!(
        tool["tool_call_id"], calls[0]["id"],
        "tool_call_id must match the preceding assistant tool_calls[].id"
    );
}

#[test]
fn to_openai_messages_assistant_with_text_and_calls() {
    let msgs = vec![
        Message::Assistant {
            content: "I'll run it".into(),
            tool_calls: vec![crate::ai::ToolCall {
                id: "c1".into(),
                name: "shell".into(),
                arguments: json!({}),
            }],
            reasoning_content: None,
        },
        Message::ToolResult {
            tool_use_id: "c1".into(),
            content: "ok".into(),
            is_error: false,
        },
    ];
    let out = to_openai_messages(&msgs);
    assert_eq!(out[0]["content"], "I'll run it");
    assert_eq!(out[0]["tool_calls"][0]["id"], "c1");
    assert_eq!(out[1]["tool_call_id"], "c1");
}

#[test]
fn to_openai_messages_plain_assistant_has_no_tool_calls_key() {
    let out = to_openai_messages(&[Message::Assistant {
        content: "hi".into(),
        tool_calls: vec![],
        reasoning_content: None,
    }]);
    assert_eq!(out[0]["content"], "hi");
    assert!(
        out[0].get("tool_calls").is_none(),
        "no tool_calls key for a plain text reply"
    );
    assert!(
        out[0].get("reasoning_content").is_none(),
        "no reasoning_content key when None"
    );
}

#[test]
fn to_openai_messages_echoes_reasoning_content() {
    // The exact invariant DeepSeek thinking mode enforces: the prior
    // assistant turn must carry its `reasoning_content` back, else
    // HTTP 400 "The `reasoning_content` in the thinking mode must be
    // passed back to the API." Regression guard.
    let msgs = vec![
        Message::Assistant {
            content: String::new(), // reasoning + tool call, no prose
            tool_calls: vec![crate::ai::ToolCall {
                id: "c9".into(),
                name: "shell".into(),
                arguments: json!({"cmd": "ls"}),
            }],
            reasoning_content: Some("let me inspect the workspace".into()),
        },
        Message::ToolResult {
            tool_use_id: "c9".into(),
            content: "ok".into(),
            is_error: false,
        },
    ];
    let out = to_openai_messages(&msgs);
    let asst = &out[0];
    assert_eq!(asst["role"], "assistant");
    assert_eq!(
        asst["reasoning_content"], "let me inspect the workspace",
        "thinking-mode reasoning must be echoed back"
    );
    // Prior-cycle invariants still hold alongside reasoning_content.
    assert!(asst["content"].is_null());
    assert_eq!(asst["tool_calls"][0]["id"], "c9");
    assert_eq!(out[1]["role"], "tool");
    assert_eq!(out[1]["tool_call_id"], "c9");
}

#[test]
fn to_openai_messages_reasoning_only_assistant() {
    let out = to_openai_messages(&[Message::Assistant {
        content: "the answer is 42".into(),
        tool_calls: vec![],
        reasoning_content: Some("42 by deduction".into()),
    }]);
    assert_eq!(out[0]["content"], "the answer is 42");
    assert_eq!(out[0]["reasoning_content"], "42 by deduction");
    assert!(out[0].get("tool_calls").is_none());
}

#[test]
fn cloud_api_parse_defaults_to_openai() {
    assert_eq!(CloudApi::parse(None), CloudApi::OpenAi);
    assert_eq!(CloudApi::parse(Some("openai")), CloudApi::OpenAi);
    assert_eq!(CloudApi::parse(Some("bogus")), CloudApi::OpenAi);
    assert_eq!(CloudApi::parse(Some("  Anthropic ")), CloudApi::Anthropic);
    assert_eq!(CloudApi::parse(Some("messages")), CloudApi::Anthropic);
}

#[test]
fn cloud_url_picks_endpoint_and_trims_slash() {
    assert_eq!(
        cloud_url("https://opencode.ai/zen/go/v1/", CloudApi::OpenAi),
        "https://opencode.ai/zen/go/v1/chat/completions"
    );
    assert_eq!(
        cloud_url("https://opencode.ai/zen/go/v1", CloudApi::Anthropic),
        "https://opencode.ai/zen/go/v1/messages"
    );
}
