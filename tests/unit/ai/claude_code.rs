use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::oneshot;

use super::lines::*;
use super::settings::*;
use super::*;
use crate::ai::hosted::REPEATED;
use crate::ai::HostedResult;
use crate::config::ProviderEntry;

fn settings() -> Settings {
    Settings {
        bin: PathBuf::from("/usr/bin/claude"),
        model: None,
        mode: Mode::Delegation,
        transport: Transport::Stream,
        session: SessionMode::Persistent,
        tools: None,
        allowed_tools: None,
        disallowed_tools: None,
        agent_tools: None,
        permission_mode: None,
        turn_timeout: Duration::from_secs(900),
        max_budget_usd: None,
        system_prompt_mode: SystemPromptMode::Append,
        extra_args: Vec::new(),
    }
}

fn plan() -> TurnPlan {
    TurnPlan {
        system_prompt: None,
        session: SessionAction::None,
        agent_server: None,
    }
}

/// What example/config.example.toml writes out acts as if it was not there, also
/// beside other settings.
#[test]
fn the_example_section_acts_like_an_empty_one() {
    let resolved = |entry: &ProviderEntry, at_prompt: bool| {
        let start = crate::config::Start {
            at_prompt,
            ..Default::default()
        };
        let entry = start.cli_entry(Some(entry));
        let bin = entry.bin.as_deref().unwrap_or(DEFAULT_BIN).into();
        Settings::from_entry(&entry, bin).unwrap()
    };
    for changes in [
        "",
        "model = \"opus\"",
        "mode = \"gateway\"",
        "mode = \"gateway\"\nagent_tools = [\"all\"]",
        "transport = \"oneshot\"",
        "session = \"ephemeral\"",
        "tools = []",
        "extra_args = [\"--debug\"]",
    ] {
        let (example, plain) = crate::config::tests::tests_example_entry("claude-cli", changes);
        for at_prompt in [true, false] {
            let (example, plain) = (resolved(&example, at_prompt), resolved(&plain, at_prompt));
            assert_eq!(format!("{example:?}"), format!("{plain:?}"), "{changes}");
            assert_eq!(build_args(&example, &plan()), build_args(&plain, &plan()));
        }
    }
    // Why the example leaves this default switched off.
    let (example, _) = crate::config::tests::tests_example_entry("claude-cli", "");
    assert!(!resolved(&example, false).may_offer());
    let written = "agent_tools = [\"send_to\", \"list_agents\", \"stop_agent\"]";
    let (example, _) = crate::config::tests::tests_example_entry("claude-cli", written);
    assert!(resolved(&example, false).may_offer());
}

#[test]
fn resident_only_for_delegation_stream_persistent() {
    let mut s = settings();
    assert!(s.resident());
    s.session = SessionMode::Ephemeral;
    assert!(!s.resident());
    let mut s = settings();
    s.transport = Transport::OneShot;
    assert!(!s.resident());
    let mut s = settings();
    s.mode = Mode::Gateway;
    assert!(!s.resident());
}

#[test]
fn delegation_stream_args_are_bidirectional_json() {
    let args = build_args(&settings(), &plan());
    assert_eq!(
        args,
        vec![
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--input-format",
            "stream-json",
        ]
    );
}

#[test]
fn oneshot_args_are_bidirectional_json_without_partial_messages() {
    let mut s = settings();
    s.transport = Transport::OneShot;
    let mut p = plan();
    p.session = SessionAction::New("11111111-2222-4333-8444-555555555555".into());
    let args = build_args(&s, &p);
    assert_eq!(
        args,
        vec![
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
            "--session-id",
            "11111111-2222-4333-8444-555555555555",
        ]
    );
}

#[test]
fn resume_replaces_session_id_on_later_turns() {
    let mut s = settings();
    s.transport = Transport::OneShot;
    let mut p = plan();
    p.session = SessionAction::Resume("abc".into());
    let args = build_args(&s, &p);
    assert!(!args.contains(&"--session-id".to_string()));
    // Nothing follows the session: the prompt is not an argument.
    assert!(args.ends_with(&["--resume".to_string(), "abc".to_string()]));
}

#[test]
fn gateway_disables_tools_and_session_persistence() {
    let mut s = settings();
    s.mode = Mode::Gateway;
    // A configured tool policy is ignored in gateway mode.
    s.tools = Some(vec!["Bash".into()]);
    let args = build_args(&s, &plan());
    let joined = args.join(" ");
    assert!(args.windows(2).any(|w| w == ["--tools", ""]));
    assert!(joined.contains("--no-session-persistence"));
    assert!(!joined.contains("--tools Bash"));
    assert_eq!(
        args,
        vec![
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--input-format",
            "stream-json",
            "--tools",
            "",
            "--strict-mcp-config",
            "--no-session-persistence",
        ]
    );
}

#[test]
fn no_tools_also_shuts_out_mcp_servers() {
    let tail = |tools: Option<Vec<&str>>, extra: &[&str]| {
        let mut s = settings();
        s.tools = tools.map(|t| t.into_iter().map(String::from).collect());
        s.extra_args = extra.iter().map(|a| a.to_string()).collect();
        // The first seven are the JSON flags every resident child gets.
        build_args(&s, &plan()).split_off(7)
    };
    assert_eq!(
        tail(Some(vec![]), &[]),
        ["--tools", "", "--strict-mcp-config"]
    );
    assert_eq!(
        tail(Some(vec![""]), &[]),
        ["--tools", "", "--strict-mcp-config"]
    );
    assert_eq!(tail(Some(vec!["Read"]), &[]), ["--tools", "Read"]);
    assert!(tail(None, &[]).is_empty());
    // The user's own servers are passed on behind it.
    assert_eq!(
        tail(Some(vec![]), &["--mcp-config", "my.json"]),
        [
            "--tools",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            "my.json"
        ]
    );
}

#[test]
fn strict_mcp_config_is_not_repeated() {
    for mode in [Mode::Gateway, Mode::Delegation] {
        let mut s = settings();
        s.mode = mode;
        s.tools = Some(Vec::new());
        s.extra_args = vec!["--strict-mcp-config".into()];
        let args = build_args(&s, &plan());
        let count = args.iter().filter(|a| *a == "--strict-mcp-config").count();
        assert_eq!(count, 1, "{args:?}");
    }
}

#[test]
fn delegation_tool_policy_is_forwarded() {
    let mut s = settings();
    s.tools = Some(vec!["Bash".into(), "Read".into()]);
    s.allowed_tools = Some(vec!["Bash(git *)".into()]);
    s.disallowed_tools = Some(vec!["WebFetch".into()]);
    s.permission_mode = Some("acceptEdits".into());
    let args = build_args(&s, &plan());
    assert!(args.windows(2).any(|w| w == ["--tools", "Bash,Read"]));
    assert!(args
        .windows(2)
        .any(|w| w == ["--allowed-tools", "Bash(git *)"]));
    assert!(args
        .windows(2)
        .any(|w| w == ["--disallowed-tools", "WebFetch"]));
    assert!(args
        .windows(2)
        .any(|w| w == ["--permission-mode", "acceptEdits"]));
}

#[test]
fn model_budget_and_extra_args_are_forwarded_in_order() {
    let mut s = settings();
    s.model = Some("opus".into());
    s.max_budget_usd = Some(0.5);
    s.extra_args = vec!["--add-dir".into(), "/tmp".into()];
    let args = build_args(&s, &plan());
    assert!(args.windows(2).any(|w| w == ["--model", "opus"]));
    assert!(args.windows(2).any(|w| w == ["--max-budget-usd", "0.5"]));
    let dir = args.iter().position(|a| a == "--add-dir").unwrap();
    assert_eq!(args[dir + 1], "/tmp");
    assert_eq!(args.len(), dir + 2);
}

#[test]
fn system_prompt_mode_selects_the_flag() {
    let mut p = plan();
    p.system_prompt = Some("be terse".into());
    let args = build_args(&settings(), &p);
    assert!(args
        .windows(2)
        .any(|w| w == ["--append-system-prompt", "be terse"]));

    let mut s = settings();
    s.system_prompt_mode = SystemPromptMode::Replace;
    let args = build_args(&s, &p);
    assert!(args
        .windows(2)
        .any(|w| w == ["--system-prompt", "be terse"]));
}

#[test]
fn ephemeral_delegation_does_not_persist_a_session() {
    let mut s = settings();
    s.session = SessionMode::Ephemeral;
    for transport in [Transport::Stream, Transport::OneShot] {
        s.transport = transport;
        let args = build_args(&s, &plan());
        assert!(args.contains(&"--no-session-persistence".to_string()));
    }
}

#[test]
fn every_mode_speaks_json_both_ways() {
    for mode in [Mode::Delegation, Mode::Gateway] {
        for transport in [Transport::Stream, Transport::OneShot] {
            for session in [SessionMode::Persistent, SessionMode::Ephemeral] {
                let mut s = settings();
                (s.mode, s.transport, s.session) = (mode, transport, session);
                let args = build_args(&s, &plan());
                for pair in [
                    ["--output-format", "stream-json"],
                    ["--input-format", "stream-json"],
                ] {
                    assert!(args.windows(2).any(|w| w == pair), "{args:?}");
                }
                assert!(args.contains(&"--verbose".to_string()), "{args:?}");
                assert_eq!(
                    args.contains(&"--include-partial-messages".to_string()),
                    transport == Transport::Stream,
                    "{args:?}"
                );
            }
        }
    }
}

#[test]
fn unknown_enum_values_are_rejected_with_the_accepted_set() {
    let mut entry = ProviderEntry {
        mode: Some("hybrid".into()),
        ..Default::default()
    };
    let err = Settings::from_entry(&entry, PathBuf::from("claude")).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("mode"), "{msg}");
    assert!(msg.contains("hybrid"), "{msg}");
    assert!(msg.contains("delegation"), "{msg}");

    entry.mode = None;
    entry.transport = Some("socket".into());
    let err = Settings::from_entry(&entry, PathBuf::from("claude")).unwrap_err();
    assert!(err.to_string().contains("transport"));
}

#[test]
fn defaults_match_the_documented_ones() {
    let s = Settings::from_entry(&ProviderEntry::default(), PathBuf::from("claude")).unwrap();
    assert_eq!(s.mode, Mode::Delegation);
    assert_eq!(s.transport, Transport::Stream);
    assert_eq!(s.session, SessionMode::Persistent);
    assert_eq!(s.system_prompt_mode, SystemPromptMode::Append);
    assert_eq!(s.turn_timeout, Duration::from_secs(900));
    assert!(s.extra_args.is_empty());
}

fn offered_plan() -> TurnPlan {
    TurnPlan {
        agent_server: Some("CONFIG".into()),
        ..plan()
    }
}

#[test]
fn the_offer_adds_the_server_and_one_allow_rule() {
    let rule = "mcp__agent-cli__*";
    // Behind the seven JSON flags.
    let tail = |s: &Settings| build_args(s, &offered_plan()).split_off(7);
    let mut s = settings();
    assert_eq!(
        tail(&s),
        ["--mcp-config", "CONFIG", "--allowed-tools", rule]
    );
    s.tools = Some(Vec::new());
    s.allowed_tools = Some(vec!["Read".into(), "Bash(git *)".into()]);
    s.permission_mode = Some("default".into());
    s.extra_args = vec!["--mcp-config".into(), "my.json".into()];
    assert_eq!(
        tail(&s),
        [
            "--tools",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            "CONFIG",
            "--allowed-tools",
            "Read,Bash(git *),mcp__agent-cli__*",
            "--permission-mode",
            "default",
            "--mcp-config",
            "my.json",
        ]
    );
    // Gateway ignores the user's tool policy, and only that.
    s.mode = Mode::Gateway;
    assert_eq!(
        tail(&s),
        [
            "--tools",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            "CONFIG",
            "--allowed-tools",
            rule,
            "--no-session-persistence",
            "--mcp-config",
            "my.json",
        ]
    );
    s.mode = Mode::Delegation;
    s.allowed_tools = Some(Vec::new());
    let args = tail(&s);
    assert!(args.windows(2).any(|w| w == ["--allowed-tools", rule]));
    // Without an offer the list goes out as it was written.
    assert!(build_args(&s, &plan())
        .windows(2)
        .any(|w| w == ["--allowed-tools", ""]));
}

#[test]
fn the_default_tools_are_offered_only_next_to_tools_of_claude_code() {
    let may = |mode, tools: Option<Vec<&str>>, agent: Option<Vec<&str>>| {
        let own = |l: Vec<&str>| l.into_iter().map(String::from).collect();
        let mut s = settings();
        (s.mode, s.tools, s.agent_tools) = (mode, tools.map(own), agent.map(own));
        s.may_offer()
    };
    assert!(may(Mode::Delegation, None, None));
    assert!(may(Mode::Delegation, Some(vec!["Read"]), None));
    assert!(!may(Mode::Delegation, Some(vec![]), None));
    assert!(!may(Mode::Delegation, Some(vec![""]), None));
    assert!(!may(Mode::Gateway, None, None));
    assert!(!may(Mode::Delegation, None, Some(vec![])));
    assert!(may(Mode::Gateway, None, Some(vec!["all"])));
    assert!(may(Mode::Delegation, Some(vec![]), Some(vec!["read"])));
}

#[test]
fn a_server_of_the_user_may_not_have_our_name() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, text: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    };
    let ours = r#"{"mcpServers":{"x":{},"agent-cli":{"command":"x"}}}"#;
    let theirs = r#"{"mcpServers":{"agent-cli2":{"command":"agent-cli"}}}"#;
    let (bad, good) = (file("bad.json", ours), file("good.json", theirs));
    let broken = file("broken.json", "{");
    let read = |extra: &[&str], agent_tools: Option<Vec<String>>, mode: Option<&str>| {
        let entry = ProviderEntry {
            extra_args: Some(extra.iter().map(|a| a.to_string()).collect()),
            agent_tools,
            mode: mode.map(String::from),
            ..Default::default()
        };
        Settings::from_entry(&entry, PathBuf::from("claude")).map_err(|e| e.to_string())
    };
    let equals = format!("--mcp-config={bad}");
    for extra in [
        vec!["--mcp-config", ours],
        vec!["--mcp-config", &bad],
        vec!["--mcp-config", &good, theirs, &bad, "--debug"],
        vec!["--mcp-config", &good, "--mcp-config", &bad],
        vec![equals.as_str()],
    ] {
        let message = read(&extra, None, None).unwrap_err();
        assert!(message.contains("extra_args"), "{message}");
        assert!(message.contains("agent_tools = []"), "{message}");
        // Nothing is offered here, so nothing is in the way.
        assert!(read(&extra, Some(vec![]), None).is_ok());
        assert!(read(&extra, None, Some("gateway")).is_ok());
    }
    for extra in [
        vec!["--mcp-config", good.as_str(), theirs],
        vec!["--mcp-config", broken.as_str(), "/no/such/file.json"],
        vec!["--mcp-config", good.as_str(), "--append", bad.as_str()],
        vec!["--mcp-config"],
    ] {
        assert!(read(&extra, None, None).is_ok(), "{extra:?}");
    }
}

#[test]
fn messages_of_one_turn_are_kept_apart() {
    // `|` stands for the start of a message.
    let joined = |deltas: &[&str]| {
        let start = r#"{"type":"stream_event","event":{"type":"message_start"}}"#.to_string();
        let lines: Vec<String> = deltas
            .iter()
            .map(|d| match *d {
                "|" => start.clone(),
                text => json!({"type": "stream_event", "event": {
                    "type": "content_block_delta",
                    "delta": {"type": "text_delta", "text": text}}})
                .to_string(),
            })
            .collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        text_of(&events(&lines, true).0)
    };
    assert_eq!(joined(&["|", "a", "|", "b", "c"]), "a\n\nbc");
    assert_eq!(joined(&["|", "a\n", "|", "b"]), "a\n\nb");
    assert_eq!(joined(&["|", "a\n", "|", "\n", "b"]), "a\n\nb");
    assert_eq!(joined(&["|", "a", "\n\n", "|", "b"]), "a\n\nb");
    assert_eq!(joined(&["|", "a", "|", "\n\n\nb"]), "a\n\n\nb");
    // A message without text in between makes no difference.
    assert_eq!(joined(&["|", "a", "|", "|", "b"]), "a\n\nb");
    assert_eq!(joined(&["|", "|", "\n", "a", "b\n"]), "\nab\n");
}

#[test]
fn an_init_line_without_our_server_gives_a_notice() {
    let notice = |servers: Value| {
        server_notice(&json!({"type": "system", "subtype": "init", "mcp_servers": servers}))
    };
    assert_eq!(
        notice(json!([{"name": "agent-cli", "status": "connected"}])),
        None
    );
    let failed = notice(json!([{"name": "agent-cli", "status": "failed"}])).unwrap();
    assert!(failed.contains("agent_tools") && failed.contains("\"failed\""));
    assert!(notice(json!([{"name": "x", "status": "connected"}])).is_some());
    assert_eq!(
        server_notice(&json!({"type": "system", "subtype": "init"})),
        None
    );
    assert_eq!(server_notice(&json!({"type": "result"})), None);
}

#[test]
fn a_transcript_names_the_calls() {
    let messages = [
        Message::User {
            content: "who?".into(),
        },
        Message::Assistant {
            content: "Looking.".into(),
            tool_calls: vec![crate::ai::ToolCall {
                id: "1".into(),
                name: "list_agents".into(),
                arguments: json!({"a": 1}),
            }],
            reasoning_content: None,
        },
        Message::ToolResult {
            tool_use_id: "1".into(),
            content: "bob".into(),
            is_error: false,
        },
    ];
    assert_eq!(
        whole_conversation(&messages),
        "User: who?\n\nAssistant: Looking.\n(tool call: list_agents {\"a\":1})\n\nTool result: bob"
    );
}

fn events(lines: &[&str], partial: bool) -> (Vec<ProviderEvent>, bool) {
    let mut st = LineState::default();
    let mut out = Vec::new();
    let mut done = false;
    for l in lines {
        let outcome = map_line(l, &mut st, partial);
        out.extend(outcome.events);
        if outcome.turn_done {
            done = true;
            break;
        }
    }
    (out, done)
}

fn text_of(evs: &[ProviderEvent]) -> String {
    evs.iter()
        .filter_map(|e| match e {
            ProviderEvent::Text { delta } => Some(delta.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn stream_event_text_deltas_become_text() {
    let (evs, done) = events(
        &[
            r#"{"type":"system","subtype":"init","tools":[]}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"He"}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"llo"}}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Hello","total_cost_usd":0.002}"#,
        ],
        true,
    );
    assert_eq!(text_of(&evs), "Hello");
    assert!(done);
    assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
}

#[test]
fn message_stop_does_not_end_the_turn() {
    // A delegation turn contains several messages; only `result` ends it.
    let (evs, done) = events(
        &[
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"a"}}}"#,
            r#"{"type":"stream_event","event":{"type":"message_stop"}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"b"}}}"#,
        ],
        true,
    );
    assert_eq!(text_of(&evs), "ab");
    assert!(!done);
    assert!(!evs.iter().any(|e| matches!(e, ProviderEvent::Done)));
}

#[test]
fn thinking_deltas_are_forwarded() {
    let (evs, _) = events(
        &[
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"hmm"}}}"#,
        ],
        true,
    );
    assert!(evs
        .iter()
        .any(|e| matches!(e, ProviderEvent::Thinking { text } if text == "hmm")));
}

#[test]
fn tool_use_never_becomes_a_tool_event() {
    // Claude Code has already executed it; emitting ToolUse would make the
    // agent loop run the same command a second time.
    let (evs, _) = events(
        &[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"8"}]}}"#,
        ],
        true,
    );
    assert!(!evs
        .iter()
        .any(|e| matches!(e, ProviderEvent::ToolUse { .. })));
    assert!(evs.is_empty());
}

#[test]
fn text_is_emitted_once_with_and_without_partial_messages() {
    let delta = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hi"}}}"#;
    let assistant = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#;
    let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"hi"}"#;
    let (with_partial, _) = events(&[delta, assistant, result], true);
    assert_eq!(text_of(&with_partial), "hi");
    let (without_partial, _) = events(&[assistant, result], false);
    assert_eq!(text_of(&without_partial), "hi");
}

#[test]
fn oneshot_result_object_yields_text_then_done() {
    let (evs, done) = events(
        &[
            r#"{"type":"result","subtype":"success","is_error":false,"result":"OK","session_id":"s1"}"#,
        ],
        false,
    );
    assert_eq!(text_of(&evs), "OK");
    assert!(done);
    assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
}

#[test]
fn result_error_yields_error_then_done() {
    let (evs, done) = events(
        &[
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"boom"}"#,
        ],
        true,
    );
    assert!(done);
    assert!(matches!(&evs[0], ProviderEvent::Error { message } if message == "boom"));
    assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
}

#[test]
fn a_failed_result_shows_its_errors() {
    let message = |line: &str| match &events(&[line], true).0[0] {
        ProviderEvent::Error { message } => message.clone(),
        other => panic!("expected an error, got {other:?}"),
    };
    assert_eq!(
        message(
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["first","second"]}"#
        ),
        "first\nsecond"
    );
    // Both sources count, without repeating the same text.
    assert_eq!(
        message(
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"a","errors":["a","b"]}"#
        ),
        "a\nb"
    );
    // The subtype alone marks a failure, and is the text of last resort.
    assert_eq!(
        message(r#"{"type":"result","subtype":"error_max_turns","is_error":false,"errors":[]}"#),
        "error_max_turns"
    );
}

#[test]
fn unknown_and_unparsable_lines_are_ignored() {
    let (evs, done) = events(
        &[
            r#"{"type":"something_new","payload":1}"#,
            "not json at all",
            "",
        ],
        true,
    );
    assert!(evs.is_empty());
    assert!(!done);
}

#[test]
fn new_user_text_sends_only_undelivered_turns() {
    let messages = vec![
        Message::System {
            content: "sys".into(),
        },
        Message::User {
            content: "first".into(),
        },
        Message::Assistant {
            content: "reply".into(),
            tool_calls: vec![],
            reasoning_content: None,
        },
        Message::User {
            content: "second".into(),
        },
    ];
    assert_eq!(join_user_since(&messages, 0), "first\n\nsecond");
    // After the first turn the child has seen entries 0..3.
    assert_eq!(join_user_since(&messages, 3), "second");
    assert_eq!(join_user_since(&messages, 4), "");
}

#[test]
fn user_line_is_a_single_json_object() {
    let line = user_line("hello");
    assert!(!line.contains('\n'));
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["type"], "user");
    assert_eq!(v["message"]["role"], "user");
    assert_eq!(v["message"]["content"][0]["text"], "hello");
}

#[test]
fn session_uuid_has_the_shape_claude_requires() {
    let id = new_session_uuid();
    let parts: Vec<&str> = id.split('-').collect();
    assert_eq!(
        parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
        vec![8, 4, 4, 4, 12]
    );
    assert!(id.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
    assert_eq!(&parts[2][0..1], "4");
    assert!(matches!(&parts[3][0..1], "8" | "9" | "a" | "b"));
    assert_ne!(id, new_session_uuid());
}

#[test]
fn resolve_bin_rejects_a_missing_executable() {
    let err = resolve_bin("definitely-not-a-real-binary-xyz").unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("definitely-not-a-real-binary-xyz"), "{msg}");
    assert!(msg.contains("bin"), "{msg}");
}

#[cfg(unix)]
mod stub {
    use super::*;
    use futures::StreamExt;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    /// Write an executable stub that stands in for `claude`.
    fn stub_bin(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join("claude-stub.sh");
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "#!/bin/sh\n{body}").unwrap();
        // Close before exec: a still-open writer makes the exec fail with
        // ETXTBSY.
        drop(f);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    /// Start a turn, retrying while the stub is momentarily unexecutable.
    ///
    /// Tests run in parallel, and a child forked by one test inherits the
    /// still-open write handle another test holds on its own stub for the
    /// instant between `fork` and `exec` — which makes exec fail with
    /// ETXTBSY ("Text file busy"). Only the fixture is racy, never the
    /// provider, so the retry lives here.
    async fn start_turn<'a>(p: &'a ClaudeCodeProvider, messages: &[Message]) -> EventStream<'a> {
        start_offering(p, messages, &[]).await
    }

    async fn start_offering<'a>(
        p: &'a ClaudeCodeProvider,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> EventStream<'a> {
        for _ in 0..50 {
            match p.complete_stream(messages, tools).await {
                Ok(stream) => return stream,
                Err(e) if e.to_string().contains("Text file busy") => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("complete_stream failed: {e}"),
            }
        }
        panic!("stub stayed busy");
    }

    fn provider(bin: PathBuf, tweak: impl FnOnce(&mut Settings)) -> ClaudeCodeProvider {
        let mut settings = super::tests::settings();
        settings.bin = bin;
        tweak(&mut settings);
        ClaudeCodeProvider {
            settings,
            context: ProviderContext {
                config_path: PathBuf::from("/tmp/config.toml"),
                api_key_env: None,
                api_key_mask: None,
            },
            session: Mutex::new(None),
            resume: Mutex::new(None),
            notices: Notices::default(),
        }
    }

    async fn drain(stream: &mut EventStream<'_>) -> Vec<ProviderEvent> {
        let mut out = Vec::new();
        while let Some(ev) = stream.next().await {
            let done = matches!(ev, ProviderEvent::Done);
            out.push(ev);
            if done {
                break;
            }
        }
        out
    }

    fn user(text: &str) -> Message {
        Message::User {
            content: text.into(),
        }
    }

    /// Run one turn to completion.
    async fn run_turn(p: &ClaudeCodeProvider, messages: &[Message]) -> Vec<ProviderEvent> {
        let mut stream = start_turn(p, messages).await;
        drain(&mut stream).await
    }

    fn assistant(text: &str) -> Message {
        Message::Assistant {
            content: text.into(),
            tool_calls: vec![],
            reasoning_content: None,
        }
    }

    /// A stub that files the arguments and the line on stdin of its n-th
    /// run as `args<n>` and `in<n>`, and goes on with `rest`, where `$n`
    /// is that number.
    fn recording_stub(dir: &std::path::Path, rest: &str) -> PathBuf {
        stub_bin(
            dir,
            &format!(
                r#"cd '{}'
echo >> runs
n=$(($(wc -l < runs)))
for a in "$@"; do printf '%s\n' "$a"; done > "args$n"
head -n 1 > "in$n"
{rest}"#,
                dir.display()
            ),
        )
    }

    const OK_RESULT: &str =
        r#"echo '{"type":"result","subtype":"success","is_error":false,"result":"ok"}'"#;

    fn recorded(dir: &std::path::Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap()
    }

    /// The prompt in a recorded stdin line, which must be one whole line.
    fn prompt_in(dir: &std::path::Path, name: &str) -> String {
        let raw = recorded(dir, name);
        assert!(raw.ends_with('\n'));
        assert_eq!(raw.lines().count(), 1);
        let v: Value = serde_json::from_str(&raw).unwrap();
        v["message"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// The value following `flag` in a recorded argument list.
    fn flag_value(dir: &std::path::Path, name: &str, flag: &str) -> Option<String> {
        let args = recorded(dir, name);
        let mut lines = args.lines();
        lines.find(|a| *a == flag)?;
        lines.next().map(str::to_string)
    }

    /// Wait until the process whose number the stub filed as `pid` is gone.
    async fn assert_ends(dir: &std::path::Path) {
        let pid = recorded(dir, "pid").trim().to_string();
        for _ in 0..250 {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            if !alive {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("child {pid} is still running");
    }

    async fn wait_for_file(path: &std::path::Path) {
        for _ in 0..500 {
            if std::fs::metadata(path).is_ok_and(|m| m.len() > 0) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{} never appeared", path.display());
    }

    /// Every combination that spawns a child per turn.
    const PER_TURN: [(Mode, Transport, SessionMode); 5] = [
        (
            Mode::Delegation,
            Transport::OneShot,
            SessionMode::Persistent,
        ),
        (Mode::Delegation, Transport::OneShot, SessionMode::Ephemeral),
        (Mode::Delegation, Transport::Stream, SessionMode::Ephemeral),
        (Mode::Gateway, Transport::OneShot, SessionMode::Persistent),
        (Mode::Gateway, Transport::Stream, SessionMode::Persistent),
    ];

    #[tokio::test]
    async fn the_prompt_is_a_json_line_on_stdin_in_every_mode() {
        let text = "say \"hi\" \\ 'there'\nsecond line\n日本語の行\t$HOME";
        let resident = (Mode::Delegation, Transport::Stream, SessionMode::Persistent);
        for (mode, transport, session) in PER_TURN.into_iter().chain([resident]) {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(dir.path(), OK_RESULT);
            let p = provider(bin, |s| {
                (s.mode, s.transport, s.session) = (mode, transport, session);
            });
            let evs = run_turn(&p, &[user(text)]).await;
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
            assert!(!evs.iter().any(|e| matches!(e, ProviderEvent::Error { .. })));
            let expected = if p.settings.incremental() {
                text.to_string()
            } else {
                format!("User: {text}")
            };
            assert_eq!(prompt_in(dir.path(), "in1"), expected);
            let args = recorded(dir.path(), "args1");
            assert!(!args.contains("second line"), "{args}");
            assert_eq!(
                flag_value(dir.path(), "args1", "--input-format").as_deref(),
                Some("stream-json")
            );
        }
    }

    #[tokio::test]
    async fn stdin_stays_open_until_the_result_and_the_child_ends_by_itself() {
        for (mode, transport, session) in PER_TURN {
            let dir = tempfile::tempdir().unwrap();
            // Descriptor 3, because a background job loses its stdin.
            let bin = recording_stub(
                dir.path(),
                r#"exec 3<&0
(cat <&3 > /dev/null; echo > eof) &
sleep 0.3
[ -e eof ] && exit 1
echo '{"type":"result","subtype":"success","is_error":false,"result":"open"}'
wait
sleep 0.2
echo > ended"#,
            );
            let p = provider(bin, |s| {
                (s.mode, s.transport, s.session) = (mode, transport, session);
            });
            let evs = run_turn(&p, &[user("hi")]).await;
            assert!(
                !evs.iter().any(|e| matches!(e, ProviderEvent::Error { .. })),
                "{evs:?}"
            );
            // `Done` came after the child had finished its own ending.
            assert!(dir.path().join("ended").exists());
        }
    }

    #[tokio::test]
    async fn a_child_that_does_not_end_after_its_result_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let bin = recording_stub(
            dir.path(),
            &format!("echo $$ > pid\n{OK_RESULT}\nexec sleep 60"),
        );
        let p = provider(bin, |s| s.transport = Transport::OneShot);
        let evs = run_turn(&p, &[user("hi")]).await;
        assert_eq!(super::tests::text_of(&evs), "ok");
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert_ends(dir.path()).await;
    }

    #[tokio::test]
    async fn a_dropped_or_timed_out_turn_kills_its_child() {
        for (mode, transport, session) in PER_TURN {
            for cancelled in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let bin = recording_stub(dir.path(), "echo $$ > pid\nexec sleep 60");
                let p = provider(bin, |s| {
                    (s.mode, s.transport, s.session) = (mode, transport, session);
                    if !cancelled {
                        s.turn_timeout = Duration::from_secs(2);
                    }
                });
                // Returns at once in every mode, so that the agent loop can
                // drop the stream when the turn is cancelled.
                let mut stream = start_turn(&p, &[user("hi")]).await;
                if cancelled {
                    let pid = dir.path().join("pid");
                    tokio::select! {
                        _ = stream.next() => panic!("no event was due"),
                        _ = wait_for_file(&pid) => {}
                    }
                } else {
                    let evs = drain(&mut stream).await;
                    assert!(
                        matches!(&evs[0], ProviderEvent::Error { message } if message.contains("timed out"))
                    );
                }
                drop(stream);
                assert_ends(dir.path()).await;
                assert!(p.resume.lock().await.is_none());
            }
        }
    }

    #[tokio::test]
    async fn a_large_prompt_passes_while_the_child_is_writing() {
        // More than one argument may hold (128 KB) and than a pipe holds.
        let text = "あ".repeat(200_000);
        for (mode, transport, session) in PER_TURN {
            let dir = tempfile::tempdir().unwrap();
            // Half a megabyte of output before the first byte is read.
            let bin = stub_bin(
                dir.path(),
                &format!(
                    r#"cd '{}'
i=0
while [ $i -lt 4000 ]; do
  printf '{{"type":"system","pad":"%0100d"}}\n' 0
  i=$((i+1))
done
head -n 1 > in1
{OK_RESULT}"#,
                    dir.path().display()
                ),
            );
            let p = provider(bin, |s| {
                (s.mode, s.transport, s.session) = (mode, transport, session);
                s.turn_timeout = Duration::from_secs(60);
            });
            let evs = run_turn(&p, &[user(&text)]).await;
            assert!(
                !evs.iter().any(|e| matches!(e, ProviderEvent::Error { .. })),
                "{evs:?}"
            );
            assert!(prompt_in(dir.path(), "in1").ends_with(&text));
        }
    }

    #[tokio::test]
    async fn a_child_that_never_reads_can_still_answer() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(
            dir.path(),
            r#"exec 0<&-
echo '{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["bad option"]}'
exit 1"#,
        );
        let p = provider(bin, |s| s.transport = Transport::OneShot);
        let evs = run_turn(&p, &[user(&"x".repeat(300_000))]).await;
        assert_eq!(evs.len(), 2);
        assert!(matches!(&evs[0], ProviderEvent::Error { message } if message == "bad option"));
    }

    #[tokio::test]
    async fn oneshot_resumes_the_session_and_sends_only_the_new_message() {
        let dir = tempfile::tempdir().unwrap();
        let bin = recording_stub(dir.path(), OK_RESULT);
        let p = provider(bin, |s| s.transport = Transport::OneShot);
        let mut history = vec![user("one")];
        run_turn(&p, &history).await;
        history.extend([assistant("ok"), user("two")]);
        run_turn(&p, &history).await;
        let id = flag_value(dir.path(), "args1", "--session-id").unwrap();
        assert_eq!(flag_value(dir.path(), "args2", "--resume"), Some(id));
        assert_eq!(prompt_in(dir.path(), "in2"), "two");
    }

    #[tokio::test]
    async fn another_system_prompt_starts_a_session_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let bin = recording_stub(dir.path(), OK_RESULT);
        let p = provider(bin, |s| s.transport = Transport::OneShot);
        let system = |text: &str| Message::System {
            content: text.into(),
        };
        run_turn(&p, &[system("a"), user("one")]).await;
        run_turn(
            &p,
            &[system("b"), user("one"), assistant("ok"), user("two")],
        )
        .await;
        assert_eq!(flag_value(dir.path(), "args2", "--resume"), None);
        assert_eq!(
            prompt_in(dir.path(), "in2"),
            "User: one\n\nAssistant: ok\n\nUser: two"
        );
    }

    #[tokio::test]
    async fn a_failed_first_turn_leaves_no_session_to_resume() {
        let dir = tempfile::tempdir().unwrap();
        let bin = recording_stub(
            dir.path(),
            &format!("[ $n = 1 ] && {{ echo 'no network' >&2; exit 1; }}\n{OK_RESULT}"),
        );
        let p = provider(bin, |s| s.transport = Transport::OneShot);
        let evs = run_turn(&p, &[user("one")]).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message } if message.contains("no network"))
        );
        run_turn(&p, &[user("one"), user("two")]).await;
        assert_eq!(flag_value(dir.path(), "args2", "--resume"), None);
        assert_ne!(
            flag_value(dir.path(), "args1", "--session-id"),
            flag_value(dir.path(), "args2", "--session-id")
        );
        assert_eq!(prompt_in(dir.path(), "in2"), "one\n\ntwo");
    }

    #[tokio::test]
    async fn a_lost_session_is_replaced_by_one_with_the_whole_conversation() {
        // Reported in the result line, or on stderr only.
        for report in [
            r#"echo '{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["No conversation found with session ID: x"]}'"#,
            "echo 'No conversation found with session ID: x' >&2",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(
                dir.path(),
                &format!("[ $n = 2 ] && {{ {report}; exit 1; }}\n{OK_RESULT}"),
            );
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            let mut history = vec![user("one")];
            run_turn(&p, &history).await;
            history.extend([assistant("ok"), user("two")]);
            let evs = run_turn(&p, &history).await;
            assert_eq!(evs.len(), 2);
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message } if message.contains("No conversation found"))
            );

            history.push(user("three"));
            let evs = run_turn(&p, &history).await;
            assert_eq!(super::tests::text_of(&evs), "ok");
            assert_eq!(flag_value(dir.path(), "args3", "--resume"), None);
            let id = flag_value(dir.path(), "args3", "--session-id").unwrap();
            assert_eq!(
                prompt_in(dir.path(), "in3"),
                "User: one\n\nAssistant: ok\n\nUser: two\n\nUser: three"
            );

            history.extend([assistant("ok"), user("four")]);
            run_turn(&p, &history).await;
            assert_eq!(flag_value(dir.path(), "args4", "--resume"), Some(id));
            assert_eq!(prompt_in(dir.path(), "in4"), "four");
        }
    }

    #[tokio::test]
    async fn another_failure_keeps_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let bin = recording_stub(
            dir.path(),
            &format!("[ $n = 2 ] && {{ echo 'overloaded' >&2; exit 1; }}\n{OK_RESULT}"),
        );
        let p = provider(bin, |s| s.transport = Transport::OneShot);
        for _ in 0..3 {
            run_turn(&p, &[user("hi")]).await;
        }
        let id = flag_value(dir.path(), "args1", "--session-id");
        assert_eq!(flag_value(dir.path(), "args3", "--resume"), id);
    }

    #[tokio::test]
    async fn reset_starts_a_new_one_shot_session() {
        let dir = tempfile::tempdir().unwrap();
        let bin = recording_stub(dir.path(), OK_RESULT);
        let p = provider(bin, |s| s.transport = Transport::OneShot);
        run_turn(&p, &[user("one")]).await;
        p.reset_conversation().await;
        run_turn(&p, &[user("two")]).await;
        assert_eq!(flag_value(dir.path(), "args2", "--resume"), None);
        assert_ne!(
            flag_value(dir.path(), "args1", "--session-id"),
            flag_value(dir.path(), "args2", "--session-id")
        );
        assert_eq!(prompt_in(dir.path(), "in2"), "two");
    }

    #[tokio::test]
    async fn reset_replaces_the_resident_child() {
        let dir = tempfile::tempdir().unwrap();
        let bin = recording_stub(
            dir.path(),
            &format!("echo $$ > pid\n{OK_RESULT}\nexec sleep 60"),
        );
        let p = provider(bin, |_| {});
        run_turn(&p, &[user("one"), assistant("ok"), user("two")]).await;
        assert_eq!(
            prompt_in(dir.path(), "in1"),
            "User: one\n\nAssistant: ok\n\nUser: two"
        );
        p.reset_conversation().await;
        assert_ends(dir.path()).await;
        // Shorter than what the first child was sent: a count that had
        // survived would hide the message.
        run_turn(&p, &[user("three")]).await;
        assert_eq!(prompt_in(dir.path(), "in2"), "three");
    }

    #[tokio::test]
    async fn resident_child_serves_two_turns() {
        let dir = tempfile::tempdir().unwrap();
        // One turn's worth of events per line read from stdin, numbered by
        // a counter the process keeps. A fresh child per turn would reset
        // it to 1, so "turn2" proves the same process served both turns.
        let bin = stub_bin(
            dir.path(),
            r#"
n=0
while IFS= read -r line; do
  n=$((n+1))
  printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"turn%s"}}}\n' "$n"
  printf '{"type":"result","subtype":"success","is_error":false,"result":"done"}\n'
done
"#,
        );
        let p = provider(bin, |_| {});
        let mut history = vec![user("one")];
        let evs = run_turn(&p, &history).await;
        assert_eq!(super::tests::text_of(&evs), "turn1");

        history.push(Message::Assistant {
            content: "turn1".into(),
            tool_calls: vec![],
            reasoning_content: None,
        });
        history.push(user("two"));
        let evs = run_turn(&p, &history).await;
        assert_eq!(super::tests::text_of(&evs), "turn2");
    }

    #[tokio::test]
    async fn non_zero_exit_yields_one_error_then_done() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(
            dir.path(),
            "echo 'No conversation found with session ID: x' >&2\nexit 1",
        );
        let p = provider(bin, |s| s.transport = Transport::OneShot);
        let evs = run_turn(&p, &[user("hi")]).await;
        assert_eq!(evs.len(), 2);
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message } if message.contains("No conversation found"))
        );
        assert!(matches!(evs[1], ProviderEvent::Done));
    }

    #[tokio::test]
    async fn unparsable_oneshot_output_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(dir.path(), "echo 'not json'");
        let p = provider(bin, |s| s.transport = Transport::OneShot);
        let evs = run_turn(&p, &[user("hi")]).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message } if message.contains("could not parse"))
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
    }

    #[tokio::test]
    async fn a_stuck_child_times_out_and_the_provider_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(dir.path(), "sleep 30");
        // Generous enough that spawning the stub under a loaded test run
        // cannot be mistaken for the timeout under test.
        let p = provider(bin, |s| s.turn_timeout = Duration::from_secs(2));
        let evs = run_turn(&p, &[user("hi")]).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message } if message.contains("timed out"))
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        // The dead session was cleared, so the next turn starts a new child.
        assert!(p.session.lock().await.is_none());
    }

    #[tokio::test]
    async fn gateway_turn_streams() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(
            dir.path(),
            r#"printf '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hi"}}}\n'
printf '{"type":"result","subtype":"success","is_error":false,"result":"hi"}\n'"#,
        );
        let p = provider(bin, |s| s.mode = Mode::Gateway);
        let evs = run_turn(&p, &[user("hello")]).await;
        assert_eq!(super::tests::text_of(&evs), "hi");
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
    }

    // --- agent-cli's own tools -------------------------------------------

    const RESIDENT: (Mode, Transport, SessionMode) =
        (Mode::Delegation, Transport::Stream, SessionMode::Persistent);

    fn every_mode() -> impl Iterator<Item = (Mode, Transport, SessionMode)> {
        PER_TURN.into_iter().chain([RESIDENT])
    }

    fn tool(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: format!("Does {name}."),
            schema: json!({"type": "object"}),
        }
    }

    /// A provider that offers `send_to` and `list_agents` in any mode.
    fn offering(
        bin: PathBuf,
        (mode, transport, session): (Mode, Transport, SessionMode),
    ) -> ClaudeCodeProvider {
        provider(bin, |s| {
            (s.mode, s.transport, s.session) = (mode, transport, session);
            s.agent_tools = Some(vec!["send_to".into(), "list_agents".into()]);
            s.turn_timeout = Duration::from_secs(30);
        })
    }

    fn both() -> Vec<ToolSpec> {
        vec![tool("send_to"), tool("list_agents")]
    }

    /// The MCP message as Claude Code sends it.
    fn request(id: &str, message: Value) -> String {
        json!({"type": "control_request", "request_id": id, "request": {
            "subtype": "mcp_message", "server_name": "agent-cli", "message": message}})
        .to_string()
    }

    fn call_line(id: &str, tool: &str) -> String {
        request(
            id,
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": tool, "arguments": {"to": id}}}),
        )
    }

    /// Shell: write `line`, which holds no single quote.
    fn say(line: &str) -> String {
        format!("printf '%s\\n' '{line}'\n")
    }

    /// Shell: file the next line on stdin at the end of `got`.
    const TAKE: &str = "IFS= read -r line; printf '%s\\n' \"$line\" >> got\n";

    /// Shell: go on with further turns, if there are any, until the end of
    /// the input.
    const MORE_TURNS: &str = r#"while IFS= read -r line; do
  printf '%s\n' "$line" >> later
  echo '{"type":"result","subtype":"success","is_error":false,"result":"ok"}'
done"#;

    fn got(dir: &std::path::Path) -> Vec<Value> {
        recorded(dir, "got")
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// What the model is told in the answer to a call: text and error flag.
    fn told(answer: &Value) -> (String, bool) {
        let result = &answer["response"]["response"]["mcp_response"]["result"];
        (
            result["content"][0]["text"].as_str().unwrap().to_string(),
            result["isError"].as_bool().unwrap(),
        )
    }

    type Reply = oneshot::Sender<HostedResult>;

    async fn next_call(stream: &mut EventStream<'_>) -> (String, Value, Reply) {
        match stream.next().await {
            Some(ProviderEvent::HostedCall { name, args, reply }) => (name, args, reply),
            other => panic!("expected a call, got {other:?}"),
        }
    }

    fn answer(reply: Reply, content: &str, is_error: bool) {
        reply
            .send(HostedResult {
                content: content.into(),
                is_error,
            })
            .unwrap();
    }

    fn no_error(evs: &[ProviderEvent]) {
        assert!(
            !evs.iter().any(|e| matches!(e, ProviderEvent::Error { .. })),
            "{evs:?}"
        );
    }

    fn runs(dir: &std::path::Path) -> usize {
        recorded(dir, "runs").lines().count()
    }

    #[tokio::test]
    async fn every_mode_offers_the_tools_and_answers_a_call() {
        for mode in every_mode() {
            let dir = tempfile::tempdir().unwrap();
            let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
            let bin = recording_stub(
                dir.path(),
                &[
                    &say(&request("R1", list)),
                    TAKE,
                    &say(&call_line("R2", "send_to")),
                    &say(&call_line("R3", "list_agents")),
                    TAKE,
                    TAKE,
                    OK_RESULT,
                    "\n",
                    MORE_TURNS,
                ]
                .concat(),
            );
            let p = offering(bin, mode);
            let mut stream = start_offering(&p, &[user("hi")], &both()).await;
            let (name, args, first) = next_call(&mut stream).await;
            assert_eq!((name.as_str(), &args), ("send_to", &json!({"to": "R2"})));
            let (name, _, second) = next_call(&mut stream).await;
            assert_eq!(name, "list_agents");
            // Answered in another order than asked.
            answer(second, "none", false);
            answer(first, "user denied", true);
            let evs = drain(&mut stream).await;
            drop(stream);
            no_error(&evs);
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));

            let got = got(dir.path());
            let tools = &got[0]["response"]["response"]["mcp_response"]["result"]["tools"];
            assert_eq!(tools.as_array().unwrap().len(), 2);
            let of = |id: &str| {
                let mut hits = got.iter().filter(|a| a["response"]["request_id"] == id);
                let hit = told(hits.next().unwrap());
                assert!(hits.next().is_none());
                hit
            };
            assert_eq!(of("R2"), ("user denied".to_string(), true));
            assert_eq!(of("R3"), ("none".to_string(), false));
            let rule = flag_value(dir.path(), "args1", "--allowed-tools");
            assert_eq!(rule.as_deref(), Some("mcp__agent-cli__*"));
            let config = flag_value(dir.path(), "args1", "--mcp-config").unwrap();
            assert!(config.contains(r#""type":"sdk""#), "{config}");
        }
    }

    /// Neither a request with the id of an earlier one nor a new request
    /// around the same message runs the tool again, also in a later turn of
    /// the same child.
    #[tokio::test]
    async fn a_repeated_call_runs_once() {
        let dir = tempfile::tempdir().unwrap();
        let call = say(&call_line("R2", "send_to"));
        let mut again: Value = serde_json::from_str(&call_line("R2", "send_to")).unwrap();
        again["request_id"] = json!("R9");
        let again = say(&again.to_string());
        let ok = format!("{OK_RESULT}\n");
        let script = [
            &call, &call, &again, TAKE, TAKE, &call, TAKE, &ok, TAKE, &call, TAKE, &ok, MORE_TURNS,
        ];
        let bin = recording_stub(dir.path(), &script.concat());
        let p = offering(
            bin,
            (Mode::Delegation, Transport::Stream, SessionMode::Persistent),
        );
        let mut stream = start_offering(&p, &[user("hi")], &both()).await;
        let (_, _, reply) = next_call(&mut stream).await;
        // Time for the repeated ones, which come at once.
        let early = tokio::time::timeout(Duration::from_millis(300), stream.next()).await;
        assert!(early.is_err(), "{early:?}");
        answer(reply, "one", false);
        let evs = drain(&mut stream).await;
        no_error(&evs);
        assert!(!evs
            .iter()
            .any(|e| matches!(e, ProviderEvent::HostedCall { .. })));
        drop(stream);
        let mut stream = start_offering(&p, &[user("hi"), user("b")], &both()).await;
        let evs = drain(&mut stream).await;
        no_error(&evs);
        assert!(!evs
            .iter()
            .any(|e| matches!(e, ProviderEvent::HostedCall { .. })));
        assert_eq!(runs(dir.path()), 1);

        let answers: Vec<_> = got(dir.path())
            .iter()
            .filter(|v| v["type"] == "control_response")
            .map(|v| {
                (
                    v["response"]["request_id"].as_str().unwrap().to_string(),
                    told(v),
                )
            })
            .collect();
        let refused = (REPEATED.to_string(), true);
        assert_eq!(
            answers,
            [
                ("R9".to_string(), refused.clone()),
                ("R2".to_string(), ("one".to_string(), false)),
                ("R2".to_string(), refused.clone()),
                ("R2".to_string(), refused),
            ]
        );
    }

    /// Where nothing is offered unasked, the start is that without the
    /// feature: also a server of the user's may then be called agent-cli.
    #[test]
    fn the_default_tools_need_a_person_at_the_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(dir.path(), "");
        let build = |at_prompt, more: &str| {
            let mut cfg: Config = toml::from_str(&format!(
                "[provider]\nkind = \"claude-cli\"\n[provider.claude-cli]\nbin = {bin:?}\n{more}"
            ))
            .unwrap();
            cfg.start.at_prompt = at_prompt;
            ClaudeCodeProvider::from_config(&cfg, &ConfigSource::default())
        };
        let count = |at_prompt, more: &str| {
            let p = build(at_prompt, more).unwrap();
            p.offer(&both()).names().count()
        };
        assert_eq!(count(true, ""), 2);
        assert_eq!(count(false, ""), 0);
        assert_eq!(count(false, "agent_tools = [\"send_to\"]"), 1);
        let gateway = "mode = \"gateway\"";
        for at_prompt in [true, false] {
            assert!(!build(at_prompt, gateway).unwrap().capabilities().tool_use);
        }

        let own =
            r#"extra_args = ["--mcp-config", '{"mcpServers":{"agent-cli":{"command":"x"}}}']"#;
        let written = format!("{own}\nagent_tools = [\"send_to\"]");
        assert!(build(true, own).is_err());
        assert!(build(false, own).is_ok());
        assert!(build(false, &written).is_err());
        assert!(build(true, &format!("{own}\n{gateway}")).is_ok());
    }

    #[tokio::test]
    async fn without_an_offer_nothing_is_added() {
        for (mode, transport, session) in every_mode() {
            for (agent_tools, specs) in [(Some(vec![]), both()), (Some(vec!["all"]), vec![])] {
                let dir = tempfile::tempdir().unwrap();
                let p = provider(recording_stub(dir.path(), OK_RESULT), |s| {
                    (s.mode, s.transport, s.session) = (mode, transport, session);
                    s.agent_tools =
                        agent_tools.map(|l: Vec<&str>| l.into_iter().map(String::from).collect());
                });
                let mut stream = start_offering(&p, &[user("hi")], &specs).await;
                no_error(&drain(&mut stream).await);
                let args = recorded(dir.path(), "args1");
                assert!(!args.contains("mcp-config\n{"), "{args}");
                assert!(!args.contains("--allowed-tools"), "{args}");
            }
        }
    }

    #[tokio::test]
    async fn a_foreign_request_gets_an_error_answer_also_without_an_offer() {
        let ask = r#"{"type":"control_request","request_id":"P","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{}}}"#;
        for mode in every_mode() {
            for tools in [vec![], both()] {
                let dir = tempfile::tempdir().unwrap();
                let bin = recording_stub(dir.path(), &[&say(ask), TAKE, OK_RESULT].concat());
                let p = offering(bin, mode);
                let mut stream = start_offering(&p, &[user("hi")], &tools).await;
                no_error(&drain(&mut stream).await);
                let got = got(dir.path());
                assert_eq!(got[0]["response"]["subtype"], "error");
                assert_eq!(got[0]["response"]["request_id"], "P");
            }
        }
    }

    #[tokio::test]
    async fn a_call_nobody_runs_is_answered_as_not_run() {
        for mode in every_mode() {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(
                dir.path(),
                &[&say(&call_line("R", "send_to")), TAKE, OK_RESULT].concat(),
            );
            let p = offering(bin, mode);
            let mut stream = start_offering(&p, &[user("hi")], &both()).await;
            drop(next_call(&mut stream).await);
            no_error(&drain(&mut stream).await);
            assert_eq!(told(&got(dir.path())[0]), ("not run".to_string(), true));
        }
    }

    #[tokio::test]
    async fn output_goes_on_and_the_clock_stands_still_while_a_call_is_open() {
        for mode in [PER_TURN[2], PER_TURN[4], RESIDENT] {
            let text = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"meanwhile"}}}"#;
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(
                dir.path(),
                &[
                    &say(&call_line("R", "send_to")),
                    &say(text),
                    TAKE,
                    "[ $n = 1 ] && exec sleep 60\n",
                ]
                .concat(),
            );
            let mut p = offering(bin, mode);
            p.settings.turn_timeout = Duration::from_secs(2);
            let mut stream = start_offering(&p, &[user("hi")], &both()).await;
            let (_, _, reply) = next_call(&mut stream).await;
            assert!(matches!(
                stream.next().await,
                Some(ProviderEvent::Text { delta }) if delta == "meanwhile"
            ));
            let waited = tokio::time::timeout(Duration::from_secs(3), stream.next()).await;
            assert!(waited.is_err(), "{waited:?}");
            answer(reply, "ok", false);
            // It runs again afterwards.
            let evs = drain(&mut stream).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message } if message.contains("timed out")),
                "{evs:?}"
            );
            assert_eq!(told(&got(dir.path())[0]).0, "ok");
        }
    }

    #[tokio::test]
    async fn a_cancelled_call_is_withdrawn() {
        let by_request = r#"{"type":"control_cancel_request","request_id":"R"}"#.to_string();
        let by_message = request(
            "N",
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": {"requestId": "R"}}),
        );
        for mode in every_mode() {
            for (cancel, answers) in [(&by_request, 0), (&by_message, 1)] {
                let dir = tempfile::tempdir().unwrap();
                let bin = recording_stub(
                    dir.path(),
                    &[
                        ": > got\n",
                        &say(&call_line("R", "send_to")),
                        &say(cancel),
                        &TAKE.repeat(answers),
                        "while [ ! -e go ]; do sleep 0.02; done\n",
                        OK_RESULT,
                    ]
                    .concat(),
                );
                let p = offering(bin, mode);
                let mut stream = start_offering(&p, &[user("hi")], &both()).await;
                let (_, _, mut reply) = next_call(&mut stream).await;
                tokio::select! {
                    ev = stream.next() => panic!("no event was due: {ev:?}"),
                    _ = reply.closed() => {}
                }
                std::fs::write(dir.path().join("go"), "").unwrap();
                no_error(&drain(&mut stream).await);
                let got = got(dir.path());
                assert_eq!(got.len(), answers);
                assert!(got.iter().all(|a| a["response"]["request_id"] == "N"));
            }
        }
    }

    #[tokio::test]
    async fn a_result_gives_up_the_open_calls() {
        for mode in every_mode() {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(
                dir.path(),
                &[&say(&call_line("R", "send_to")), OK_RESULT, "\ncat > rest"].concat(),
            );
            let p = offering(bin, mode);
            let mut stream = start_offering(&p, &[user("hi")], &both()).await;
            let (_, _, reply) = next_call(&mut stream).await;
            no_error(&drain(&mut stream).await);
            assert!(reply.is_closed());
            drop(stream);
            let rest = dir.path().join("rest");
            if mode == RESIDENT {
                // The child lives on, so it is told.
                wait_for_file(&rest).await;
                let line = recorded(dir.path(), "rest");
                assert!(told(&serde_json::from_str(&line).unwrap()).1);
            } else {
                // Its input was closed, and it ended by itself.
                assert_eq!(recorded(dir.path(), "rest"), "");
            }
        }
    }

    #[tokio::test]
    async fn a_child_that_ends_during_a_call_fails_the_turn() {
        for mode in every_mode() {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(
                dir.path(),
                &[&say(&call_line("R", "send_to")), "echo gone >&2\nexit 3"].concat(),
            );
            let p = offering(bin, mode);
            let mut stream = start_offering(&p, &[user("hi")], &both()).await;
            let (_, _, reply) = next_call(&mut stream).await;
            let evs = drain(&mut stream).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message } if message.contains("gone")),
                "{evs:?}"
            );
            assert_eq!(evs.len(), 2);
            assert!(reply.is_closed());
        }
    }

    #[tokio::test]
    async fn large_prompts_and_results_pass_while_the_child_is_writing() {
        let text = "あ".repeat(200_000);
        let noise = r#"i=0
while [ $i -lt 4000 ]; do
  printf '{"type":"system","pad":"%0100d"}\n' 0
  i=$((i+1))
done
"#;
        for mode in every_mode() {
            let dir = tempfile::tempdir().unwrap();
            let body = [
                &format!("cd '{}'\n", dir.path().display()),
                noise,
                "head -n 1 > in1\n",
                &say(&call_line("A", "send_to")),
                &say(&call_line("B", "send_to")),
                noise,
                "head -n 2 > got\n",
                OK_RESULT,
            ]
            .concat();
            // `head` may take more than its lines from a pipe, but reads a
            // block at a time; nothing follows the lines it is given here.
            let p = offering(stub_bin(dir.path(), &body), mode);
            let mut stream = start_offering(&p, &[user(&text)], &both()).await;
            for _ in 0..2 {
                let (_, _, reply) = next_call(&mut stream).await;
                answer(reply, &text, false);
            }
            no_error(&drain(&mut stream).await);
            assert!(prompt_in(dir.path(), "in1").ends_with(&text));
            let got = got(dir.path());
            assert_eq!(got.len(), 2);
            assert!(got.iter().all(|a| told(a).0 == text));
        }
    }

    #[tokio::test]
    async fn requests_between_two_turns_are_answered_and_do_no_harm() {
        let ping = json!({"jsonrpc": "2.0", "id": 9, "method": "ping"});
        let dir = tempfile::tempdir().unwrap();
        let bin = recording_stub(
            dir.path(),
            &[
                OK_RESULT,
                "\nwhile [ ! -e go ]; do sleep 0.02; done\n",
                &say(&request("PING", ping)),
                &say(&call_line("CALL", "send_to")),
                &say(r#"{"type":"result","subtype":"success","is_error":false,"result":"stale"}"#),
                "echo > written\n",
                &TAKE.repeat(3),
                &say(r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"second"}}}"#),
                OK_RESULT,
                "\nsleep 60",
            ]
            .concat(),
        );
        let p = offering(bin, RESIDENT);
        let mut history = vec![user("one")];
        let mut stream = start_offering(&p, &history, &both()).await;
        no_error(&drain(&mut stream).await);
        drop(stream);
        std::fs::write(dir.path().join("go"), "").unwrap();
        wait_for_file(&dir.path().join("written")).await;

        history.extend([assistant("ok"), user("two")]);
        let mut stream = start_offering(&p, &history, &both()).await;
        let evs = drain(&mut stream).await;
        assert!(!evs
            .iter()
            .any(|e| matches!(e, ProviderEvent::HostedCall { .. })));
        assert_eq!(super::tests::text_of(&evs), "second");
        let got = got(dir.path());
        assert_eq!(got[0]["response"]["request_id"], "PING");
        assert!(told(&got[1]).1);
        assert_eq!(got[2]["message"]["content"][0]["text"], "two");
        assert_eq!(runs(dir.path()), 1);
    }

    #[tokio::test]
    async fn other_tools_start_a_new_conversation_with_all_of_it() {
        for mode in [RESIDENT, PER_TURN[0]] {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(dir.path(), &[OK_RESULT, "\n", MORE_TURNS].concat());
            let p = offering(bin, mode);
            let mut history = vec![user("one")];
            let turn = async |history: &[Message], tools: &[ToolSpec]| {
                let mut stream = start_offering(&p, history, tools).await;
                no_error(&drain(&mut stream).await);
            };
            turn(&history, &both()).await;
            history.extend([assistant("ok"), user("two")]);
            // The same tools in another order are the same tools.
            let mut turned = both();
            turned.reverse();
            turn(&history, &turned).await;
            let after_two = runs(dir.path());
            assert_eq!(after_two, if mode == RESIDENT { 1 } else { 2 });

            history.extend([assistant("ok"), user("three")]);
            turn(&history, &[tool("send_to")]).await;
            let last = runs(dir.path());
            assert_eq!(last, after_two + 1);
            assert_eq!(
                prompt_in(dir.path(), &format!("in{last}")),
                "User: one\n\nAssistant: ok\n\nUser: two\n\nAssistant: ok\n\nUser: three"
            );
            let resumed = flag_value(dir.path(), &format!("args{last}"), "--resume");
            assert_eq!(resumed, None);
        }
    }

    /// What the condensing of the history asks: no tools, another system
    /// prompt. One child for the summary and one for what follows.
    #[tokio::test]
    async fn condensing_the_history_costs_two_starts_and_loses_nothing() {
        let system = |text: &str| Message::System {
            content: text.into(),
        };
        for mode in [RESIDENT, PER_TURN[0]] {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(dir.path(), &[OK_RESULT, "\n", MORE_TURNS].concat());
            let p = offering(bin, mode);
            let turns = [
                (vec![system("s"), user("one")], both()),
                (vec![system("condense"), user("excerpt")], vec![]),
                (
                    vec![system("s"), system("summary"), assistant("ok"), user("two")],
                    both(),
                ),
            ];
            for (history, tools) in &turns {
                let mut stream = start_offering(&p, history, tools).await;
                no_error(&drain(&mut stream).await);
            }
            assert_eq!(runs(dir.path()), 3);
            assert_eq!(flag_value(dir.path(), "args2", "--mcp-config"), None);
            assert!(recorded(dir.path(), "args3").contains("s\nsummary\n"));
            assert_eq!(prompt_in(dir.path(), "in3"), "Assistant: ok\n\nUser: two");
        }
    }

    #[tokio::test]
    async fn a_cancelled_turn_starts_the_conversation_anew() {
        let begun = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"half"}}}"#;
        for mode in [
            RESIDENT,
            (
                Mode::Delegation,
                Transport::OneShot,
                SessionMode::Persistent,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            // The second prompt is not answered in time.
            let second = [
                "echo $$ > pid\n",
                &say(begun),
                &say(&call_line("R", "send_to")),
                "sleep 60",
            ]
            .concat();
            let bin = recording_stub(
                dir.path(),
                &format!(
                    "[ $n = 2 ] && [ ! -e pid ] && {{ {second}; }}\n{OK_RESULT}\n[ $n = 1 ] && IFS= read -r line && {{ {second}; }}"
                ),
            );
            let p = offering(bin, mode);
            let mut history = vec![user("one")];
            let mut stream = start_offering(&p, &history, &both()).await;
            no_error(&drain(&mut stream).await);
            drop(stream);

            history.extend([assistant("ok"), user("two")]);
            let mut stream = start_offering(&p, &history, &both()).await;
            let reply = loop {
                if let Some(ProviderEvent::HostedCall { reply, .. }) = stream.next().await {
                    break reply;
                }
            };
            drop(stream);
            assert!(reply.is_closed());
            assert_ends(dir.path()).await;
            assert!(p.session.lock().await.is_none());
            let before = runs(dir.path());

            history.extend([assistant("half"), user("three")]);
            let mut stream = start_offering(&p, &history, &both()).await;
            let evs = drain(&mut stream).await;
            no_error(&evs);
            assert!(!super::tests::text_of(&evs).contains("half"));
            assert_eq!(runs(dir.path()), before + 1);
            let last = before + 1;
            assert_eq!(
                prompt_in(dir.path(), &format!("in{last}")),
                "User: one\n\nAssistant: ok\n\nUser: two\n\nAssistant: half\n\nUser: three"
            );
            assert_eq!(
                flag_value(dir.path(), &format!("args{last}"), "--resume"),
                None
            );
        }
    }

    #[tokio::test]
    async fn notices_are_given_once() {
        let init = r#"{"type":"system","subtype":"init","mcp_servers":[{"name":"agent-cli","status":"failed"}]}"#;
        for mode in every_mode() {
            let dir = tempfile::tempdir().unwrap();
            let bin = recording_stub(
                dir.path(),
                &[&say(init), OK_RESULT, "\n", MORE_TURNS].concat(),
            );
            let mut p = offering(bin, mode);
            p.settings.agent_tools = Some(vec!["send_to".into(), "send_too".into()]);
            // The child has to outlive its first turn, or the second one could
            // meet it on its way out.
            for _ in 0..2 {
                let mut stream = start_offering(&p, &[user("hi")], &both()).await;
                // The turn goes on.
                no_error(&drain(&mut stream).await);
            }
            let told = p.notices.0.lock().unwrap();
            assert_eq!(told.len(), 2, "{told:?}");
            assert!(told.iter().any(|n| n.contains("\"failed\"")));
            assert!(told.iter().any(|n| n.contains("\"send_too\"")));
        }
    }

    #[tokio::test]
    async fn a_refused_mcp_config_names_the_key() {
        for mode in every_mode() {
            for (tools, hinted) in [(both(), true), (vec![], false)] {
                let dir = tempfile::tempdir().unwrap();
                let bin = stub_bin(
                    dir.path(),
                    "echo 'You cannot dynamically configure MCP servers when an enterprise MCP config is present' >&2\nexit 1",
                );
                let p = offering(bin, mode);
                let mut stream = start_offering(&p, &[user("hi")], &tools).await;
                let evs = drain(&mut stream).await;
                assert!(
                    matches!(&evs[0], ProviderEvent::Error { message }
                        if message.contains("agent_tools = []") == hinted),
                    "{evs:?}"
                );
            }
        }
    }
}
