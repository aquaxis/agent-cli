use super::*;

fn asked(asker: Option<&str>, tool: &str, args: serde_json::Value) -> String {
    let (response, _rx) = oneshot::channel();
    approval_text(&ApprovalRequest {
        asker: asker.map(str::to_string),
        tool_name: tool.into(),
        args,
        response,
    })
}

#[test]
fn an_approval_names_the_call_and_who_asks() {
    let args = serde_json::json!({"command": "echo 日本語 > \"a b\""});
    assert_eq!(
        asked(None, "bash", args.clone()),
        format!("[tool approval] bash {args}")
    );
    assert_eq!(
        asked(Some("sub-7f3a-1"), "bash", args.clone()),
        format!("[tool approval] sub-7f3a-1 bash {args}")
    );
}

/// The request scrolls away above the question, and with it who asks.
#[test]
fn a_request_taller_than_the_screen_says_so() {
    let (response, _rx) = oneshot::channel();
    let request = ApprovalRequest {
        asker: Some("sub-1".into()),
        tool_name: "bash".into(),
        args: serde_json::json!({ "command": "x".repeat(400) }),
        response,
    };
    let line = long_request_line(&request, 40, 12).unwrap();
    assert!(line.starts_with("[request of sub-1: 12 rows;"), "{line}");
    assert_eq!(long_request_line(&request, 40, 14), None);
}

#[test]
fn an_approval_cannot_carry_what_deceives_the_eye() {
    for (c, shown) in [
        ('\u{1b}', "\\u001b"), // JSON's own escape comes first.
        ('\u{7f}', "\\u{7f}"),
        ('\u{9b}', "\\u{9b}"),
        ('\u{2028}', "\\u{2028}"),
        ('\u{202e}', "\\u{202e}"),
        ('\u{200b}', "\\u{200b}"),
        ('\u{e0041}', "\\u{e0041}"),
    ] {
        let text = asked(
            None,
            "bash",
            serde_json::json!({ "command": format!("a{c}b") }),
        );
        assert_eq!(
            text,
            format!("[tool approval] bash {{\"command\":\"a{shown}b\"}}")
        );
    }
    // The name is the model's as well, and no JSON escapes it.
    assert_eq!(
        asked(None, "x\r\n\u{1b}[2Kapprove?", serde_json::json!({})),
        "[tool approval] x\\u{d}\\u{a}\\u{1b}[2Kapprove? {}"
    );
}
