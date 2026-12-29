use super::*;

fn collect(lines: &[&str]) -> Vec<ProviderEvent> {
    let mut out = Vec::new();
    for l in lines {
        let outcome = parse_ndjson_line(l);
        out.extend(outcome.events);
        if outcome.done {
            break;
        }
    }
    out
}

#[test]
fn parses_text_chunks_and_done() {
    let evs = collect(&[
        r#"{"message":{"role":"assistant","content":"Hi"},"done":false}"#,
        r#"{"message":{"role":"assistant","content":" there"},"done":false}"#,
        r#"{"done":true}"#,
    ]);
    let mut text = String::new();
    let mut done_count = 0;
    for ev in evs {
        match ev {
            ProviderEvent::Text { delta } => text.push_str(&delta),
            ProviderEvent::Done => done_count += 1,
            _ => {}
        }
    }
    assert_eq!(text, "Hi there");
    assert_eq!(done_count, 1);
}

#[test]
fn parses_tool_calls() {
    let line = r#"{"message":{"role":"assistant","content":"","tool_calls":[{"id":"t1","function":{"name":"shell","arguments":{"cmd":"ls"}}}]},"done":false}"#;
    let outcome = parse_ndjson_line(line);
    assert!(!outcome.done);
    let tool = outcome.events.iter().find_map(|e| {
        if let ProviderEvent::ToolUse { id, name, args } = e {
            Some((id.clone(), name.clone(), args.clone()))
        } else {
            None
        }
    });
    let (id, name, args) = tool.expect("tool_use missing");
    assert_eq!(id, "t1");
    assert_eq!(name, "shell");
    assert_eq!(args.get("cmd").and_then(|v| v.as_str()), Some("ls"));
}

#[test]
fn empty_line_returns_no_events() {
    let outcome = parse_ndjson_line("");
    assert!(outcome.events.is_empty());
    assert!(!outcome.done);
}

#[test]
fn invalid_json_is_silently_skipped() {
    let outcome = parse_ndjson_line("not-json");
    assert!(outcome.events.is_empty());
    assert!(!outcome.done);
}

/// Emit `message.thinking` as `ProviderEvent::Thinking`. When both thinking and content
/// exist in the same frame, emit in Thinking -> Text order.
#[test]
fn parses_thinking_field_emits_thinking_event() {
    let line = r#"{"message":{"role":"assistant","thinking":"reason about the prompt","content":"hello"},"done":false}"#;
    let outcome = parse_ndjson_line(line);
    assert!(!outcome.done);
    assert_eq!(
        outcome.events.len(),
        2,
        "expected Thinking + Text, got: {:?}",
        outcome.events
    );
    match &outcome.events[0] {
        ProviderEvent::Thinking { text } => {
            assert_eq!(text, "reason about the prompt");
        }
        other => panic!("first event should be Thinking, got: {other:?}"),
    }
    match &outcome.events[1] {
        ProviderEvent::Text { delta } => {
            assert_eq!(delta, "hello");
        }
        other => panic!("second event should be Text, got: {other:?}"),
    }
}

/// Empty `message.thinking` is not emitted (same policy as the existing content empty-string skip).
#[test]
fn empty_thinking_is_not_emitted() {
    let line = r#"{"message":{"role":"assistant","thinking":"","content":"x"},"done":false}"#;
    let outcome = parse_ndjson_line(line);
    let thinking_count = outcome
        .events
        .iter()
        .filter(|e| matches!(e, ProviderEvent::Thinking { .. }))
        .count();
    assert_eq!(thinking_count, 0, "empty thinking should not emit");
    let text_count = outcome
        .events
        .iter()
        .filter(|e| matches!(e, ProviderEvent::Text { .. }))
        .count();
    assert_eq!(text_count, 1, "non-empty content should still emit Text");
}

/// A thinking-only frame (no content or tool_calls) still emits a Thinking event.
/// Covers the case where `glm-5.1:cloud` streams a long thinking phase before the response.
#[test]
fn thinking_only_frame_emits_only_thinking() {
    let line = r#"{"message":{"role":"assistant","thinking":"step 1: ..."},"done":false}"#;
    let outcome = parse_ndjson_line(line);
    assert_eq!(outcome.events.len(), 1);
    assert!(matches!(
        &outcome.events[0],
        ProviderEvent::Thinking { text } if text == "step 1: ..."
    ));
}

// --- Request body: model name preserved verbatim ---

#[test]
fn build_chat_body_preserves_cloud_tag() {
    let msgs = vec![Message::User {
        content: "hi".into(),
    }];
    let body = build_chat_body("glm-5.2:cloud", &msgs, &[], None);
    assert_eq!(
        body.get("model").and_then(|v| v.as_str()),
        Some("glm-5.2:cloud"),
        "the :cloud tag must be sent verbatim"
    );
    assert_eq!(body.get("stream").and_then(|v| v.as_bool()), Some(true));
    // No tools provided -> no tools key.
    assert!(body.get("tools").is_none());
    // No temperature -> no options key.
    assert!(body.get("options").is_none());
}

#[test]
fn build_chat_body_includes_temperature_when_set() {
    let msgs = vec![Message::User {
        content: "hi".into(),
    }];
    let body = build_chat_body("glm-5.2:cloud", &msgs, &[], Some(0.5));
    assert!(body.get("options").is_some());
}

// --- Transient-error classification ---

#[test]
fn is_transient_503_overloaded_is_true() {
    assert!(is_transient(
        503,
        r#"{"error":"model 'glm-5.2' is temporarily overloaded, please retry shortly"}"#
    ));
}

#[test]
fn is_transient_503_generic_is_true() {
    assert!(is_transient(503, "service unavailable"));
}

#[test]
fn is_transient_retryable_statuses() {
    assert!(is_transient(429, ""));
    assert!(is_transient(500, ""));
    assert!(is_transient(502, ""));
    assert!(is_transient(504, ""));
}

#[test]
fn is_transient_400_404_is_false() {
    assert!(!is_transient(400, "bad request"));
    assert!(!is_transient(404, r#"{"error":"model not found"}"#));
}

#[test]
fn is_transient_matches_body_phrases_case_insensitive() {
    assert!(is_transient(400, "Please Retry shortly"));
    assert!(is_transient(403, "the model is OVERLOADED"));
    assert!(!is_transient(400, "permanent configuration error"));
}

// --- Backoff schedule is bounded ---

#[test]
fn backoff_delay_is_exponential_and_capped() {
    assert_eq!(backoff_delay_ms(0), 1000);
    assert_eq!(backoff_delay_ms(1), 2000);
    assert_eq!(backoff_delay_ms(2), 4000);
    assert_eq!(backoff_delay_ms(3), 8000);
    // Capped at 8s for all higher attempts; never overflows.
    assert_eq!(backoff_delay_ms(4), 8000);
    assert_eq!(backoff_delay_ms(10), 8000);
    assert_eq!(backoff_delay_ms(64), 8000);
}
