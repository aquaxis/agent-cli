use super::*;

fn run_frames(frames: &[&str]) -> Vec<ProviderEvent> {
    let mut state = ClaudeParseState::default();
    let mut out = Vec::new();
    for f in frames {
        let outcome = handle_frame(f, &mut state);
        out.extend(outcome.events);
        if outcome.done {
            break;
        }
    }
    out
}

#[test]
fn parses_text_delta() {
    let evs = run_frames(&[
        r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hello"}}"#,
        r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":", world"}}"#,
        r#"{"type":"message_stop"}"#,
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
fn parses_thinking_delta() {
    let evs = run_frames(&[
        r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"thinking..."}}"#,
        r#"{"type":"message_stop"}"#,
    ]);
    let has_thinking = evs
        .iter()
        .any(|e| matches!(e, ProviderEvent::Thinking { text } if text == "thinking..."));
    assert!(has_thinking);
}

#[test]
fn parses_tool_use_block() {
    let evs = run_frames(&[
        r#"{"type":"content_block_start","content_block":{"type":"tool_use","id":"toolu_1","name":"shell"}}"#,
        r#"{"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{\"cmd\":\"ls"}}"#,
        r#"{"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"\"}"}}"#,
        r#"{"type":"content_block_stop"}"#,
        r#"{"type":"message_stop"}"#,
    ]);
    let tool = evs.iter().find_map(|e| {
        if let ProviderEvent::ToolUse { id, name, args } = e {
            Some((id.clone(), name.clone(), args.clone()))
        } else {
            None
        }
    });
    let (id, name, args) = tool.expect("tool_use missing");
    assert_eq!(id, "toolu_1");
    assert_eq!(name, "shell");
    assert_eq!(args.get("cmd").and_then(|v| v.as_str()), Some("ls"));
}

#[test]
fn handles_error_frame() {
    let evs = run_frames(&[r#"{"type":"error","error":{"message":"boom"}}"#]);
    let has_err = evs
        .iter()
        .any(|e| matches!(e, ProviderEvent::Error { message } if message == "boom"));
    assert!(has_err);
}

#[test]
fn prompt_cache_marks_system_tools_and_last_message() {
    let mut body = json!({
        "model": "claude-opus-4-7",
        "system": "be terse",
        "tools": [{"name": "a"}, {"name": "b"}],
        "messages": [
            {"role": "user", "content": "first"},
            {"role": "assistant", "content": "second"}
        ],
    });
    apply_prompt_cache(&mut body);

    // system became a text block with cache_control
    let sys = &body["system"][0];
    assert_eq!(sys["text"], "be terse");
    assert_eq!(sys["cache_control"]["type"], "ephemeral");
    // only the LAST tool is marked
    assert!(body["tools"][0].get("cache_control").is_none());
    assert_eq!(body["tools"][1]["cache_control"]["type"], "ephemeral");
    // only the LAST message's content block is marked
    assert!(body["messages"][0]["content"].is_string());
    assert_eq!(
        body["messages"][1]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(body["messages"][1]["content"][0]["text"], "second");
}

#[test]
fn prompt_cache_marks_last_block_of_array_content() {
    // tool_result messages already carry array content.
    let mut body = json!({
        "messages": [{
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]
        }],
    });
    apply_prompt_cache(&mut body);
    assert_eq!(
        body["messages"][0]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
}

#[test]
fn prompt_cache_is_noop_for_absent_sections() {
    let mut body = json!({"model": "x"});
    apply_prompt_cache(&mut body);
    assert!(body.get("system").is_none());
    assert!(body.get("tools").is_none());
    assert!(body.get("messages").is_none());
}

#[test]
fn a_claude_version_is_read_from_any_form_of_the_id() {
    for (model, version) in [
        ("claude-opus-4-7", Some((4, 7))),
        ("claude-opus-5-5", Some((5, 5))),
        ("claude-fable-5", Some((5, 0))),
        ("claude-haiku-4-5-20251001", Some((4, 5))),
        ("claude-opus-4-20250514", Some((4, 0))),
        ("claude-3-7-sonnet-20250219", Some((3, 7))),
        ("claude-3-haiku-20240307", Some((3, 0))),
        ("us.anthropic.claude-sonnet-4-5-20250929-v1:0", Some((4, 5))),
        ("claude-opus-4-5@20251101", Some((4, 5))),
        ("claude-mythos-preview", None),
        ("minimax-m3.1-flash", None),
    ] {
        assert_eq!(claude_version(model), version, "{model}");
    }
}
