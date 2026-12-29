use super::*;

#[test]
fn prompt_with_reply_to_serializes() {
    let msg = IpcMessage::Prompt {
        from: AgentId::new(),
        from_name: Some("tester".into()),
        text: "hello".into(),
        reply_to: Some(PathBuf::from("/tmp/reply.sock")),
    };
    let json = serde_json::to_string(&msg).unwrap();
    assert!(
        json.contains("\"reply_to\""),
        "serialized JSON should contain reply_to: {json}"
    );
}

#[test]
fn prompt_without_reply_to_defaults_none() {
    let json = r#"{"kind":"prompt","from":"abc","from_name":"tester","text":"hi"}"#;
    let msg: IpcMessage = serde_json::from_str(json).unwrap();
    match msg {
        IpcMessage::Prompt { reply_to, .. } => {
            assert!(reply_to.is_none(), "reply_to should default to None");
        }
        other => panic!("expected Prompt, got {:?}", other),
    }
}

#[test]
fn shutdown_roundtrips() {
    let json = serde_json::to_string(&IpcMessage::Shutdown).unwrap();
    assert_eq!(json, r#"{"kind":"shutdown"}"#);
    let back: IpcMessage = serde_json::from_str(&json).unwrap();
    assert!(matches!(back, IpcMessage::Shutdown));
}

/// The context delivery's wire shape, and the guarantee the fallback rests
/// on: an agent that does not know this kind answers with a parse error
/// rather than failing, so the sender can resend as a prompt.
#[test]
fn context_serializes_and_roundtrips() {
    let msg = IpcMessage::Context {
        from: AgentId::new(),
        from_name: Some("reviewer".into()),
        text: "the result".into(),
    };
    let json = serde_json::to_string(&msg).unwrap();
    assert!(json.contains(r#""kind":"context""#), "{json}");
    match serde_json::from_str::<IpcMessage>(&json).unwrap() {
        IpcMessage::Context {
            from_name, text, ..
        } => {
            assert_eq!(from_name.as_deref(), Some("reviewer"));
            assert_eq!(text, "the result");
        }
        other => panic!("expected Context, got {other:?}"),
    }
}

/// Adding a variant must not move any existing one: these are the bytes
/// v0.16.0 wrote, and a peer of either version has to keep reading them.
#[test]
fn the_existing_variants_keep_their_wire_shape() {
    let id: AgentId = "agent-01ABC".parse().unwrap();
    let cases = [
        (
            IpcMessage::Prompt {
                from: id.clone(),
                from_name: Some("a".into()),
                text: "t".into(),
                reply_to: None,
            },
            r#"{"kind":"prompt","from":"agent-01ABC","from_name":"a","text":"t","reply_to":null}"#,
        ),
        (
            IpcMessage::PromptReply {
                from: id.clone(),
                text: "r".into(),
                outcome: None,
                cut_off: Vec::new(),
            },
            r#"{"kind":"prompt_reply","from":"agent-01ABC","text":"r"}"#,
        ),
        (IpcMessage::Ack { id: 0 }, r#"{"kind":"ack","id":0}"#),
        (
            IpcMessage::Error {
                message: "m".into(),
            },
            r#"{"kind":"error","message":"m"}"#,
        ),
        (IpcMessage::Ping, r#"{"kind":"ping"}"#),
        (IpcMessage::Pong, r#"{"kind":"pong"}"#),
        (IpcMessage::Shutdown, r#"{"kind":"shutdown"}"#),
    ];
    for (msg, expected) in cases {
        assert_eq!(serde_json::to_string(&msg).unwrap(), expected);
    }
}

#[test]
fn an_unknown_kind_is_a_parse_error_not_a_panic() {
    let err = serde_json::from_str::<IpcMessage>(r#"{"kind":"from_the_future","text":"x"}"#);
    assert!(
        err.is_err(),
        "an unknown kind must fail to parse so the receiver can answer with an error"
    );
}

#[test]
fn prompt_reply_serializes() {
    let msg = IpcMessage::PromptReply {
        from: AgentId::new(),
        text: "response text".into(),
        outcome: None,
        cut_off: Vec::new(),
    };
    let json = serde_json::to_string(&msg).unwrap();
    assert!(
        json.contains("\"kind\":\"prompt_reply\""),
        "serialized JSON should contain kind:prompt_reply: {json}"
    );
}

#[test]
fn prompt_reply_roundtrip() {
    let msg = IpcMessage::PromptReply {
        from: AgentId::new(),
        text: "roundtrip text".into(),
        outcome: Some(TurnOutcome::Failed {
            message: "no key".into(),
        }),
        cut_off: vec!["at the limit".into()],
    };
    let json = serde_json::to_string(&msg).unwrap();
    let deserialized: IpcMessage = serde_json::from_str(&json).unwrap();
    match deserialized {
        IpcMessage::PromptReply {
            from,
            text,
            outcome,
            cut_off,
        } => {
            assert_eq!(text, "roundtrip text");
            assert_eq!(cut_off, ["at the limit"]);
            assert_eq!(
                outcome,
                Some(TurnOutcome::Failed {
                    message: "no key".into()
                })
            );
            // from is an AgentId — we can't compare directly, but verify it exists
            let _ = from;
        }
        other => panic!("expected PromptReply, got {:?}", other),
    }
}

/// Both directions of a mixed pair: an older agent's reply has no outcome,
/// and an older agent ignores a field it does not know.
#[test]
fn a_reply_without_an_outcome_is_an_answer() {
    let old = r#"{"kind":"prompt_reply","from":"agent-01ABC","text":"r"}"#;
    match serde_json::from_str::<IpcMessage>(old).unwrap() {
        IpcMessage::PromptReply {
            text,
            outcome,
            cut_off,
            ..
        } => {
            assert_eq!(outcome, None);
            assert!(cut_off.is_empty());
            assert_eq!(reply_result(text, outcome), Ok("r".to_string()));
        }
        other => panic!("expected PromptReply, got {other:?}"),
    }
    let newer = r#"{"kind":"prompt_reply","from":"agent-01ABC","text":"r","later":{"a":1}}"#;
    assert!(serde_json::from_str::<IpcMessage>(newer).is_ok());
}

#[test]
fn a_failed_or_cancelled_turn_is_an_error_and_its_text_says_so() {
    for (outcome, expected) in [
        (
            TurnOutcome::Failed {
                message: "401".into(),
            },
            "the turn failed: 401",
        ),
        (
            TurnOutcome::Cancelled,
            "turn was cancelled; no answer was produced",
        ),
    ] {
        assert_eq!(outcome.reply_text(""), expected);
        let partial = outcome.reply_text("half");
        assert_eq!(partial, format!("{expected}\npartial answer:\nhalf"));
        assert_eq!(
            reply_result(partial.clone(), Some(outcome)),
            Err(partial),
            "never taken for an answer"
        );
    }
    assert_eq!(TurnOutcome::Answered.reply_text("a"), "a");
    assert_eq!(TurnOutcome::Answered.reply_text(""), "(no text response)");
}
