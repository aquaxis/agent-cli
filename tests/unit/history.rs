use super::*;

#[test]
fn a_long_text_loses_its_middle_only() {
    assert_eq!(cut_middle("short", 10), None);
    let cut = cut_middle(&format!("ab{}yz", "x".repeat(96)), 2).unwrap();
    assert_eq!(cut, "abxx\n… [92 characters left out] …\nxxyz");
    // Wide characters weigh three, and none is split.
    let cut = cut_middle(&"あ".repeat(40), 3).unwrap();
    assert_eq!(cut, "ああ\n… [36 characters left out] …\nああ");
    assert!(cut_middle("xy", 0).unwrap().contains("[2 characters"));
}

fn sys(s: &str) -> Message {
    Message::System { content: s.into() }
}
fn user(s: &str) -> Message {
    Message::User { content: s.into() }
}
fn asst(s: &str) -> Message {
    Message::Assistant {
        content: s.into(),
        tool_calls: vec![],
        reasoning_content: None,
    }
}

#[test]
fn estimate_is_weighted_chars_over_four_including_overhead() {
    // 12 narrow chars (8 + 4), no tool calls, no reasoning: each message
    // adds the 16-unit envelope, so (12 + 32) / 4 = 11.
    let msgs = vec![user("abcdefgh"), asst("ijkl")];
    assert_eq!(estimate_tokens(&msgs), 11);
}

#[test]
fn old_span_excludes_system_prefix_and_recent_turns() {
    let msgs = vec![
        sys("persona"),
        user("u1"),
        asst("a1"),
        user("u2"),
        asst("a2"),
        user("u3"),
    ];
    // keep_recent_turns = 2 → keep last 2 (a2,u3); old span = [1,4)
    let span = old_span(&msgs, 2).expect("span");
    assert_eq!(span, 1..4);
}

#[test]
fn old_span_none_when_all_recent_or_system() {
    assert!(old_span(&[sys("s"), sys("s2")], 4).is_none());
    let msgs = vec![sys("s"), user("u1"), asst("a1")];
    assert!(old_span(&msgs, 4).is_none(), "keep covers everything");
}

#[test]
fn render_transcript_tags_roles() {
    let t = render_transcript(&[user("hi"), asst("yo")]);
    assert_eq!(t, "User: hi\n\nAssistant: yo");
}

fn asst_call(content: &str, id: &str) -> Message {
    Message::Assistant {
        content: content.into(),
        tool_calls: vec![crate::ai::ToolCall {
            id: id.into(),
            name: "shell".into(),
            arguments: serde_json::json!({}),
        }],
        reasoning_content: None,
    }
}
fn tr(id: &str) -> Message {
    Message::ToolResult {
        tool_use_id: id.into(),
        content: "ok".into(),
        is_error: false,
    }
}

#[test]
fn old_span_does_not_split_assistant_toolresult_pair() {
    // Without the boundary guard, keep=1 would put the span end at index
    // 3 (the ToolResult), summarizing away its Assistant{tool_calls} at
    // index 2 and orphaning the tool message. The guard must pull `end`
    // back to 2 so the pair stays in the kept tail.
    let msgs = vec![
        sys("persona"),       // 0
        user("u1"),           // 1
        asst_call("a", "c1"), // 2  (Assistant with tool_calls)
        tr("c1"),             // 3  (its ToolResult)
    ];
    let span = old_span(&msgs, 1).expect("span");
    assert_eq!(span, 1..2, "boundary pulled back before the pair");
    // The kept tail [2..] starts with the Assistant, not the ToolResult.
    assert!(matches!(msgs[span.end], Message::Assistant { .. }));
}

#[test]
fn old_span_walks_back_over_multiple_tool_results() {
    let msgs = vec![
        sys("p"),             // 0
        user("u"),            // 1
        asst_call("a", "c1"), // 2
        tr("c1"),             // 3
        tr("c2"),             // 4  (multi-tool turn)
    ];
    // keep=1 → raw end=4 (tr c2); guard walks 4→3→2.
    let span = old_span(&msgs, 1).expect("span");
    assert_eq!(span, 1..2);
}
fn tr_big(id: &str, content: &str) -> Message {
    Message::ToolResult {
        tool_use_id: id.into(),
        content: content.into(),
        is_error: false,
    }
}

#[test]
fn cjk_text_estimates_heavier_than_the_latin_rule() {
    // 8 wide chars + 16 per-message overhead = 40 weighted units -> 10
    // tokens, versus the latin rule's 8/4 = 2. The estimate must err high
    // for CJK: an under-estimate is exactly what let the real request
    // blow past the provider's window while the budget said it fit.
    let msgs = vec![user("一二三四五六七八")];
    assert_eq!(estimate_tokens(&msgs), 10);
    let msgs2 = vec![user("abcdefgh")];
    assert_eq!(estimate_tokens(&msgs2), 6); // 8+16=24 /4 = 6
}

#[test]
fn estimate_counts_tool_call_arguments_and_reasoning() {
    let a = Message::Assistant {
        content: "running".into(),
        tool_calls: vec![crate::ai::ToolCall {
            id: "call-0123456789abcdef".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "x"}),
        }],
        reasoning_content: Some("chain-of-thought hidden from content".into()),
    };
    // content(7)+overhead(16)+args json+ids+reasoning chars, all /4 —
    // strictly more than the content-only rule ever counted (23/4=5).
    assert!(estimate_tokens(&[a]) > 5);
}

#[test]
fn truncate_cuts_only_the_oversized_kept_tool_result() {
    let big = "x".repeat(400);
    let mut msgs = vec![sys("p"), user("u"), asst("a"), tr_big("c1", &big)];
    // keep=1: the kept window is the last message (the ToolResult).
    let n = truncate_tail_tool_results(&mut msgs, 1, 100);
    assert_eq!(n, 1);
    match &msgs[3] {
        Message::ToolResult { content, .. } => {
            assert!(content.starts_with("xxx"), "head kept");
            assert!(content.contains("truncated"), "marker present: {content}");
            assert!(content.len() < 300, "much smaller than the original");
        }
        other => panic!("expected the tool result, got {other:?}"),
    }
}

#[test]
fn truncate_leaves_results_within_the_budget_untouched() {
    let small = "y".repeat(50);
    let mut msgs = vec![tr_big("c1", &small)];
    let n = truncate_tail_tool_results(&mut msgs, 1, 100);
    assert_eq!(n, 0);
    match &msgs[0] {
        Message::ToolResult { content, .. } => {
            assert_eq!(content.len(), 50, "untouched within the budget");
        }
        other => panic!("expected the tool result, got {other:?}"),
    }
}

#[test]
fn truncate_never_touches_the_old_span() {
    let big = "z".repeat(400);
    let mut msgs = vec![
        sys("p"),
        user("u"),
        asst("a"),
        tr_big("c1", &big),
        asst("last"),
    ];
    // keep=1 keeps only the last message (not a ToolResult) — nothing in
    // the kept window is oversized, the old span's monster stays (the
    // summarizer/drop path owns it).
    let n = truncate_tail_tool_results(&mut msgs, 1, 100);
    assert_eq!(n, 0);
    match &msgs[3] {
        Message::ToolResult { content, .. } => {
            assert_eq!(content.len(), 400, "old span untouched");
        }
        other => panic!("expected the tool result, got {other:?}"),
    }
}

#[test]
fn earlier_summaries_are_eligible_again() {
    let msgs = vec![
        sys("persona"),
        sys("[Summary of 4 earlier message(s)]\nfirst"),
        sys("[Summary of 3 earlier message(s)]\nsecond"),
        user("u1"),
        asst("a1"),
        user("u2"),
    ];
    // The persona stays; both summaries and u1 are the old span.
    let span = old_span(&msgs, 2).expect("span");
    assert_eq!(span, 1..4);
}

#[test]
fn summaries_alone_can_be_folded() {
    let msgs = vec![
        sys("persona"),
        sys("[Summary of 4 earlier message(s)]\nfirst"),
        sys("[Summary of 3 earlier message(s)]\nsecond"),
        user("u1"),
    ];
    let span = old_span(&msgs, 1).expect("span");
    assert_eq!(span, 1..3);
}
