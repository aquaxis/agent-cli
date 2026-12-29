use std::future::Future;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::oneshot;

use super::exec::*;
use super::link::*;
use super::rpc::*;
use super::settings::*;
use super::spacing::*;
use super::turn::*;
use super::*;
use crate::ai::hosted::{codex_result, REPEATED};
use crate::ai::{HostedResult, ProviderEvent};
use crate::config::ProviderEntry;

fn settings() -> Settings {
    Settings {
        bin: PathBuf::from("/usr/bin/codex"),
        model: None,
        transport: Transport::Items,
        session: SessionMode::Persistent,
        sandbox: DEFAULT_SANDBOX.to_string(),
        add_dir: Vec::new(),
        approval_policy: None,
        bypass_sandbox_and_approvals: false,
        skip_git_repo_check: true,
        turn_timeout: Duration::from_secs(900),
        extra_args: Vec::new(),
        app_server: false,
        agent_tools: None,
        notices: Vec::new(),
    }
}

fn plan(session: SessionAction) -> TurnPlan {
    TurnPlan {
        prompt: "hi".into(),
        session,
        // build_args reads neither field: they ride only to the commit
        // points inside the turn drivers.
        delivered: 0,
        system: None,
        offered: None,
    }
}

/// What example/config.example.toml writes out acts as if it was not there, also
/// beside other settings.
#[test]
fn the_example_section_acts_like_an_empty_one() {
    // The settings, the arguments of `codex exec` and the parameters of the
    // app-server; or the error.
    let resolved = |entry: &ProviderEntry, at_prompt: bool| {
        let start = crate::config::Start {
            at_prompt,
            ..Default::default()
        };
        let entry = start.cli_entry(Some(entry));
        let bin = entry.bin.as_deref().unwrap_or(DEFAULT_BIN).into();
        match Settings::from_entry(&entry, bin) {
            Ok(s) => format!(
                "{s:?}\n{:?}\n{}",
                build_args(&s, &plan(s.session_action(None))),
                thread_params(&s, Path::new("/work"))
            ),
            Err(e) => e.to_string(),
        }
    };
    for changes in [
        "",
        "model = \"m\"",
        "transport = \"items\"",
        "transport = \"oneshot\"",
        "app_server = true",
        "app_server = false",
        "session = \"ephemeral\"",
        "sandbox = \"read-only\"",
        "add_dir = [\"/data\"]",
        "bypass_sandbox_and_approvals = true",
        // Only `codex exec` can carry these out: agent-cli changes to it.
        "skip_git_repo_check = false",
        "extra_args = [\"--search\"]",
        "extra_args = [\"-c\", \"approval_policy=on-request\"]",
        "agent_tools = [\"send_to\"]",
    ] {
        let (example, plain) = crate::config::tests::tests_example_entry("codex-cli", changes);
        for at_prompt in [true, false] {
            assert_eq!(
                resolved(&example, at_prompt),
                resolved(&plain, at_prompt),
                "{changes}"
            );
        }
    }
    // Why the example leaves these defaults switched off.
    for (default, beside) in [
        ("transport = \"app-server\"", "skip_git_repo_check = false"),
        ("approval_policy = \"never\"", "transport = \"items\""),
        (
            "agent_tools = [\"send_to\", \"list_agents\", \"stop_agent\"]",
            "",
        ),
    ] {
        let written = format!("{default}\n{beside}");
        let (_, written) = crate::config::tests::tests_example_entry("codex-cli", &written);
        let (_, absent) = crate::config::tests::tests_example_entry("codex-cli", beside);
        assert_ne!(resolved(&written, false), resolved(&absent, false));
    }
}

#[test]
fn new_leg_args_are_probe_verifyable() {
    let args = build_args(&settings(), &plan(SessionAction::New));
    assert_eq!(
        args,
        vec![
            "--json",
            "-s",
            "workspace-write",
            "--skip-git-repo-check",
            "-"
        ]
    );
}

#[test]
fn resume_leg_flags_precede_the_subcommand() {
    // Live-verified geometry: `codex exec resume [OPTIONS] [SESSION_ID]`
    // rejects exec-level flags placed after the subcommand ("unexpected
    // argument '-s' found", probe of the wired backend), while flags on
    // the exec level before it reach the resumed run.
    let args = build_args(&settings(), &plan(SessionAction::Resume("tid".into())));
    assert_eq!(
        args,
        vec![
            "--json",
            "-s",
            "workspace-write",
            "--skip-git-repo-check",
            "resume",
            "tid",
            "-"
        ]
    );
}

#[test]
fn ephemeral_leg_adds_the_flag_and_never_resumes() {
    let mut s = settings();
    s.session = SessionMode::Ephemeral;
    let args = build_args(&s, &plan(SessionAction::None));
    assert!(args.contains(&"--ephemeral".to_string()));
    assert!(!args.contains(&"resume".to_string()));
}

#[test]
fn sandbox_model_and_policy_flags_are_forwarded() {
    let mut s = settings();
    s.sandbox = "danger-full-access".into();
    s.model = Some("gpt-5.6-terra".into());
    s.approval_policy = Some("never".into());
    s.add_dir = vec!["/tmp".into()];
    let args = build_args(&s, &plan(SessionAction::New));
    assert!(args.windows(2).any(|w| w == ["-s", "danger-full-access"]));
    assert!(args.windows(2).any(|w| w == ["-m", "gpt-5.6-terra"]));
    assert!(args
        .windows(2)
        .any(|w| w == ["-c", "approval_policy=never"]));
    assert!(args.windows(2).any(|w| w == ["--add-dir", "/tmp"]));
}

#[test]
fn bypass_and_trust_flags_are_honored() {
    let mut s = settings();
    s.bypass_sandbox_and_approvals = true;
    s.skip_git_repo_check = false;
    let args = build_args(&s, &plan(SessionAction::New));
    assert!(args.contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
    assert!(!args.contains(&"--skip-git-repo-check".to_string()));
}

/// `oneshot` runs the same command as `items`: JSON output, and the prompt
/// on stdin instead of in the process list.
#[test]
fn oneshot_reads_json_and_keeps_the_prompt_off_the_argv() {
    let mut s = settings();
    s.transport = Transport::OneShot;
    let args = build_args(&s, &plan(SessionAction::New));
    assert_eq!(args.first().unwrap(), "--json");
    assert_eq!(args.last().unwrap(), "-");
    assert!(!args.contains(&"hi".to_string()));
    assert!(!args.contains(&"--output-last-message".to_string()));
    assert_eq!(args, build_args(&settings(), &plan(SessionAction::New)));
}

#[test]
fn unknown_enum_values_are_rejected_with_the_accepted_set() {
    let mut entry = ProviderEntry {
        transport: Some("socket".into()),
        ..Default::default()
    };
    let err = Settings::from_entry(&entry, PathBuf::from("codex")).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("transport"), "{msg}");
    assert!(msg.contains("items"), "{msg}");

    entry.transport = None;
    entry.session = Some("hybrid".into());
    let err = Settings::from_entry(&entry, PathBuf::from("codex")).unwrap_err();
    assert!(err.to_string().contains("session"));
}

fn parsed(entry: ProviderEntry) -> Result<Settings> {
    Settings::from_entry(&entry, PathBuf::from("codex"))
}

/// The three spellings that write the app-server into the config.
fn written_app_server() -> Vec<ProviderEntry> {
    let entry = |transport: Option<&str>, app_server| ProviderEntry {
        transport: transport.map(Into::into),
        app_server,
        ..Default::default()
    };
    vec![
        entry(None, Some(true)),
        entry(Some("app-server"), None),
        entry(Some("app-server"), Some(true)),
    ]
}

fn args(list: &[&str]) -> Option<Vec<String>> {
    Some(list.iter().map(|a| a.to_string()).collect())
}

/// Every spelling of the wire selects it, the two together included, and
/// takes the settings that have a counterpart in its protocol.
#[test]
fn a_written_app_server_takes_every_setting_with_a_counterpart() {
    for base in written_app_server() {
        let alone = parsed(base.clone()).unwrap();
        assert_eq!(alone.transport, Transport::AppServer);
        assert!(alone.notices.is_empty(), "{:?}", alone.notices);

        let full = parsed(ProviderEntry {
            skip_git_repo_check: Some(true),
            bypass_sandbox_and_approvals: Some(true),
            add_dir: args(&["."]),
            extra_args: args(&["-c", "model=whatever", "--enable=x", "--strict-config"]),
            ..base
        })
        .unwrap();
        assert_eq!(full.transport, Transport::AppServer);
        assert!(full.notices.is_empty(), "{:?}", full.notices);
    }
}

/// Next to a written app-server, a setting it cannot carry out is an error
/// that names the setting, both spellings and the way out.
#[test]
fn a_written_app_server_rejects_what_only_exec_can_do() {
    for base in written_app_server() {
        let cases = [
            (
                "skip_git_repo_check",
                ProviderEntry {
                    skip_git_repo_check: Some(false),
                    ..base.clone()
                },
            ),
            (
                "extra_args (\"--color\")",
                ProviderEntry {
                    extra_args: args(&["-c", "a=b", "--color", "never"]),
                    ..base.clone()
                },
            ),
        ];
        for (name, entry) in cases {
            let msg = parsed(entry).unwrap_err().to_string();
            assert!(msg.contains("conflicts"), "{msg}");
            assert!(msg.contains(name), "expected {name} named: {msg}");
            assert!(msg.contains("app_server = true"), "{msg}");
            assert!(msg.contains("transport = \"app-server\""), "{msg}");
            assert!(msg.contains("transport = \"items\""), "{msg}");
        }
        // Empty lists ask for nothing.
        let empty = parsed(ProviderEntry {
            add_dir: Some(Vec::new()),
            extra_args: Some(Vec::new()),
            ..base
        })
        .unwrap();
        assert_eq!(empty.transport, Transport::AppServer);
    }
}

#[test]
fn an_exec_transport_contradicts_app_server_true() {
    for transport in ["items", "oneshot"] {
        let msg = parsed(ProviderEntry {
            app_server: Some(true),
            transport: Some(transport.into()),
            ..Default::default()
        })
        .unwrap_err()
        .to_string();
        assert!(msg.contains("conflicts"), "{msg}");
        assert!(
            msg.contains(&format!("transport = \"{transport}\"")),
            "{msg}"
        );
        assert!(msg.contains("app_server = true"), "{msg}");
    }
}

/// With no wire written, a setting only `codex exec` can carry out selects
/// `items`, and a notice names the setting.
#[test]
fn an_exec_only_setting_falls_back_to_items_with_a_notice() {
    let skip = ProviderEntry {
        skip_git_repo_check: Some(false),
        ..Default::default()
    };
    let extra = ProviderEntry {
        extra_args: args(&["--color", "never"]),
        ..Default::default()
    };
    for (name, entry) in [("skip_git_repo_check = false", skip), ("--color", extra)] {
        let s = parsed(entry.clone()).unwrap();
        assert_eq!(s.transport, Transport::Items);
        assert_eq!(s.notices.len(), 1, "{:?}", s.notices);
        assert!(s.notices[0].contains(name), "{}", s.notices[0]);
        assert!(
            s.notices[0].contains("transport = \"items\""),
            "{}",
            s.notices[0]
        );

        // Written out, the same mode needs no notice.
        let s = parsed(ProviderEntry {
            transport: Some("items".into()),
            ..entry
        })
        .unwrap();
        assert_eq!(s.transport, Transport::Items);
        assert!(s.notices.is_empty(), "{:?}", s.notices);
    }
}

#[test]
fn a_written_exec_wire_stays_what_it_is() {
    for (transport, app_server, want) in [
        (Some("items"), None, Transport::Items),
        (Some("oneshot"), None, Transport::OneShot),
        (Some("items"), Some(false), Transport::Items),
        (None, Some(false), Transport::Items),
    ] {
        let s = parsed(ProviderEntry {
            transport: transport.map(Into::into),
            app_server,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(s.transport, want);
        assert!(s.notices.is_empty(), "{:?}", s.notices);
    }
}

#[test]
fn only_the_configuration_flags_pass_to_the_app_server() {
    let first = |list: &[&str]| {
        let list = args(list).unwrap();
        first_exec_only_arg(&list).map(str::to_string)
    };
    assert_eq!(
        first(&["-c", "a=b", "--config", "c=d", "--config=e=f"]),
        None
    );
    assert_eq!(first(&["--enable", "x", "--disable", "y"]), None);
    assert_eq!(
        first(&["--enable=x", "--disable=y", "--strict-config"]),
        None
    );
    // The value of a flag is not looked at as a flag.
    assert_eq!(first(&["-c", "--color"]), None);
    assert_eq!(first(&["-c", "a=b", "--color"]), Some("--color".into()));
    assert_eq!(first(&["-c"]), Some("-c".into()));
    assert_eq!(first(&["-i", "pic.png"]), Some("-i".into()));
}

fn params_of(tweak: impl FnOnce(&mut Settings)) -> Value {
    let mut s = settings();
    s.transport = Transport::AppServer;
    tweak(&mut s);
    thread_params(&s, Path::new("/work"))
}

#[test]
fn thread_params_carry_the_settings() {
    let p = params_of(|_| {});
    let want = json!({"cwd":"/work","sandbox":"workspace-write","approvalPolicy":"never"});
    assert_eq!(p, want);

    let p = params_of(|s| {
        s.sandbox = "read-only".into();
        s.model = Some("m".into());
        s.approval_policy = Some("on-request".into());
        s.add_dir = vec!["/abs".into(), "rel".into()];
    });
    assert_eq!(p["sandbox"], "read-only");
    assert_eq!(p["model"], "m");
    assert_eq!(p["approvalPolicy"], "on-request");
    assert_eq!(
        p["runtimeWorkspaceRoots"],
        json!(["/work", "/abs", "/work/rel"])
    );

    let p = params_of(|s| {
        s.bypass_sandbox_and_approvals = true;
        s.approval_policy = Some("on-request".into());
    });
    assert_eq!(p["sandbox"], "danger-full-access");
    assert_eq!(p["approvalPolicy"], "never");

    // A policy in `extra_args` is not overridden by the default.
    let p = params_of(|s| {
        s.extra_args = args(&["-c", "approval_policy=on-request"]).unwrap();
    });
    assert!(p.get("approvalPolicy").is_none(), "{p}");
}

#[test]
fn the_approval_policy_is_read_as_codex_reads_it() {
    assert_eq!(approval_param("never"), "never");
    assert_eq!(approval_param("\"never\""), "never");
    assert_eq!(approval_param("on-failure"), "on-request");
    assert_eq!(
        approval_param("{granular={rules=false}}"),
        json!({"granular":{"rules":false}})
    );
    let s = parsed(ProviderEntry {
        approval_policy: Some("on-failure".into()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(s.transport, Transport::AppServer);
    assert_eq!(s.notices.len(), 1, "{:?}", s.notices);
    assert!(s.notices[0].contains("on-failure") && s.notices[0].contains("on-request"));
    // `codex exec` reads the value itself.
    let s = parsed(ProviderEntry {
        approval_policy: Some("on-failure".into()),
        transport: Some("items".into()),
        ..Default::default()
    })
    .unwrap();
    assert!(s.notices.is_empty());
}

/// `codex exec` cannot call tools of agent-cli, whichever setting chose it.
#[test]
fn written_agent_tools_need_the_app_server() {
    let entry = |tools: &[&str], transport: Option<&str>, app_server| ProviderEntry {
        agent_tools: args(tools),
        transport: transport.map(Into::into),
        app_server,
        ..Default::default()
    };
    let fallback = ProviderEntry {
        skip_git_repo_check: Some(false),
        ..entry(&["bash"], None, None)
    };
    for (entry, wire, remedy) in [
        (
            entry(&["bash"], Some("items"), None),
            "\"items\"",
            "transport = \"app-server\"",
        ),
        (
            entry(&["mcp"], Some("oneshot"), None),
            "\"oneshot\"",
            "transport = \"app-server\"",
        ),
        (
            entry(&["all"], None, Some(false)),
            "\"items\"",
            "remove app_server = false",
        ),
        (fallback, "\"items\"", "remove skip_git_repo_check = false"),
    ] {
        let msg = parsed(entry.clone()).unwrap_err().to_string();
        assert!(msg.contains("agent_tools conflicts"), "{msg}");
        assert!(msg.contains(wire) && msg.contains(remedy), "{msg}");
        assert!(msg.contains("set it to []"), "{msg}");
        // Empty or left out it asks for nothing, and nothing is offered.
        for none in [Some(Vec::new()), None] {
            let s = parsed(ProviderEntry {
                agent_tools: none,
                ..entry.clone()
            })
            .unwrap();
            assert!(!s.offers_tools());
        }
    }
    assert!(parsed(entry(&["bash"], None, None)).unwrap().offers_tools());
    assert!(parsed(entry(&[], Some("app-server"), None)).is_ok_and(|s| !s.offers_tools()));
    assert!(parsed(ProviderEntry::default()).unwrap().offers_tools());
}

#[test]
fn two_messages_of_a_turn_are_a_blank_line_apart() {
    let joined = |parts: &[(&str, &str)]| {
        let mut spacing = Spacing::new();
        let text = |(item, t): &(&str, &str)| spacing.text(item, t.to_string());
        parts.iter().map(text).collect::<String>()
    };
    for (parts, want) in [
        (
            &[("1", "Hel"), ("1", "lo"), ("2", "FINAL")][..],
            "Hello\n\nFINAL",
        ),
        (&[("1", "a\n"), ("2", "b")], "a\n\nb"),
        (&[("1", "a\n\n"), ("2", "b")], "a\n\nb"),
        (&[("1", "a\n\n\n"), ("2", "b")], "a\n\n\nb"),
        (&[("1", "a"), ("2", "\n\nb")], "a\n\nb"),
        (&[("1", "a"), ("2", "\nb")], "a\n\nb"),
        // The line feeds can come one by one.
        (
            &[("1", "a"), ("2", "\n"), ("2", "\n"), ("2", "b")],
            "a\n\nb",
        ),
        (&[("1", "a"), ("2", "\n"), ("2", "b")], "a\n\nb"),
        (&[("1", ""), ("2", "b"), ("3", "")], "b"),
        // One message stays what it is.
        (&[("1", "\n\na\n"), ("1", "b\n\n\n")], "\n\na\nb\n\n\n"),
    ] {
        assert_eq!(joined(parts), want, "{parts:?}");
    }
    let mut spacing = Spacing::new();
    assert_eq!(spacing.line("x"), "x\n");
    assert_eq!(spacing.text("1", "a".into()), "a");
    assert_eq!(spacing.line("x"), "\nx\n");
    assert_eq!(spacing.text("1", "b".into()), "b");
    assert_eq!(spacing.line("x"), "\nx\n");
    assert_eq!(spacing.text("2", "c".into()), "\nc");
}

#[test]
fn defaults_match_the_documented_ones() {
    let s = Settings::from_entry(&ProviderEntry::default(), PathBuf::from("codex")).unwrap();
    assert_eq!(s.transport, Transport::AppServer);
    assert!(s.notices.is_empty());
    assert_eq!(s.session, SessionMode::Persistent);
    assert_eq!(s.sandbox, "workspace-write");
    assert!(s.skip_git_repo_check);
    assert!(!s.bypass_sandbox_and_approvals);
    assert_eq!(s.turn_timeout, Duration::from_secs(900));
    assert!(s.extra_args.is_empty());
}

/// Each known request gets its own form of a refusal.
#[test]
fn every_known_server_request_is_refused_in_its_form() {
    let denied = json!({"decision":{"denied":{"rejection":"agent-cli grants no approvals"}}});
    for (method, want) in [
        (
            "item/commandExecution/requestApproval",
            json!({"decision":"decline"}),
        ),
        (
            "item/fileChange/requestApproval",
            json!({"decision":"decline"}),
        ),
        (
            "item/permissions/requestApproval",
            json!({"permissions":{},"scope":"turn"}),
        ),
        ("item/tool/requestUserInput", json!({"answers":{}})),
        (
            "mcpServer/elicitation/request",
            json!({"action":"decline","content":null,"_meta":null}),
        ),
        ("item/tool/call", json!({"contentItems":[],"success":false})),
        ("applyPatchApproval", denied.clone()),
        ("execCommandApproval", denied),
    ] {
        let (answer, line) = refusal(method, &json!({}));
        assert_eq!(answer.unwrap(), want, "{method}");
        assert!(line.contains("refused"), "{line}");
    }
    let (answer, line) = refusal("item/new/thing", &Value::Null);
    assert_eq!(answer.unwrap_err()["code"], -32601);
    assert!(line.contains("item/new/thing"), "{line}");

    let (_, line) = refusal(
        "item/commandExecution/requestApproval",
        &json!({"command":"rm\n-rf x"}),
    );
    assert!(line.ends_with(": rm -rf x"), "{line}");
    let (_, line) = refusal("execCommandApproval", &json!({"command":["ls","-l"]}));
    assert!(line.ends_with(": ls -l"), "{line}");
}

fn events(lines: &[&str]) -> (Vec<ProviderEvent>, bool, Option<String>) {
    let mut st = LineState::default();
    let mut out = Vec::new();
    let mut done = false;
    for l in lines {
        let outcome = map_line(l, &mut st);
        out.extend(outcome.events);
        if outcome.turn_done {
            done = true;
            break;
        }
    }
    (out, done, st.thread.clone())
}

fn text_of(evs: &[ProviderEvent]) -> String {
    evs.iter()
        .filter_map(|e| match e {
            ProviderEvent::Text { delta } => Some(delta.clone()),
            _ => None,
        })
        .collect()
}

/// The probe-recorded fresh-leg transcript, verbatim shapes.
#[test]
fn fresh_leg_stream_maps_to_text_and_pins_the_thread() {
    let (evs, done, thread) = events(&[
        r#"{"type":"thread.started","thread_id":"01a1aa4b-7794-7982-a688-b57decc9a63d"}"#,
        r#"{"type":"turn.started"}"#,
        r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"P1OK"}}"#,
        r#"{"type":"turn.completed","usage":{"input_tokens":12702,"cached_input_tokens":9984,"cache_write_input_tokens":0,"output_tokens":7,"reasoning_output_tokens":0}}"#,
    ]);
    assert_eq!(text_of(&evs), "P1OK");
    assert!(!done); // EOF ends the turn, not turn.completed
    assert_eq!(
        thread.as_deref(),
        Some("01a1aa4b-7794-7982-a688-b57decc9a63d")
    );
    assert!(!evs.iter().any(|e| matches!(e, ProviderEvent::Done)));
}

/// The probe-recorded delegation transcript: command_execution items are
/// observed but never become tool events.
#[test]
fn command_execution_items_never_become_tool_events() {
    let (evs, done, _) = events(&[
        r#"{"type":"thread.started","thread_id":"tid"}"#,
        r#"{"type":"turn.started"}"#,
        r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"I’ll run the requested command."}}"#,
        r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"/bin/bash -lc 'echo BIPROBE9'","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#,
        r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"/bin/bash -lc 'echo BIPROBE9'","aggregated_output":"BIPROBE9\n","exit_code":0,"status":"completed"}}"#,
        r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"DELEG1"}}"#,
        r#"{"type":"turn.completed","usage":{"input_tokens":26343}}"#,
    ]);
    assert_eq!(text_of(&evs), "I’ll run the requested command.DELEG1");
    assert!(!evs
        .iter()
        .any(|e| matches!(e, ProviderEvent::ToolUse { .. })));
    assert!(!done);
}

#[test]
fn turn_failed_yields_error_then_done_and_ends_the_turn() {
    let (evs, done, _) = events(&[
        r#"{"type":"thread.started","thread_id":"tid"}"#,
        r#"{"type":"turn.started"}"#,
        r#"{"type":"error","message":"The 'no-such-model-xyz' model is not supported when using Codex with a ChatGPT account."}"#,
        r#"{"type":"turn.failed","error":{"message":"The 'no-such-model-xyz' model is not supported when using Codex with a ChatGPT account."}}"#,
        r#"{"type":"turn.completed"}"#,
    ]);
    assert!(done);
    assert!(matches!(
        &evs[0],
        ProviderEvent::Error { message } if message.contains("no-such-model-xyz")
    ));
    assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
}

#[test]
fn item_error_is_forwarded_without_ending_the_turn() {
    let (evs, done, _) = events(&[
        r#"{"type":"item.completed","item":{"id":"item_0","type":"error","message":"Model metadata for `no-such-model-xyz` not found."}}"#,
    ]);
    assert!(!done);
    assert!(matches!(
        &evs[0],
        ProviderEvent::Error { message } if message.contains("no-such-model-xyz")
    ));
}

#[test]
fn unknown_and_unparsable_lines_are_ignored() {
    let (evs, done, _) = events(&[
        r#"{"type":"turn.started"}"#,
        "not json at all",
        "",
        r#"{"type":"something_new","payload":1}"#,
    ]);
    assert!(evs.is_empty());
    assert!(!done);
}

#[test]
fn resume_not_found_matches_only_the_probe_recorded_signature() {
    assert!(is_resume_not_found(
        "Error: thread/resume: thread/resume failed: no rollout found for thread id 00000000-0000-0000-0000-000000000000 (code -32600)"
    ));
    assert!(!is_resume_not_found(
        "Not inside a trusted directory and --skip-git-repo-check was not specified."
    ));
    assert!(!is_resume_not_found(
        "The 'no-such-model-xyz' model is not supported when using Codex with a ChatGPT account."
    ));
}

#[test]
fn new_user_text_sends_only_undelivered_turns() {
    let messages = vec![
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
    assert_eq!(join_user_since(&messages, 2), "second");
    assert_eq!(join_user_since(&messages, 3), "");
}

#[test]
fn fresh_prompt_names_the_calls_agent_cli_ran() {
    let messages = vec![
        Message::Assistant {
            content: String::new(),
            tool_calls: vec![crate::ai::ToolCall {
                id: "hosted-1".into(),
                name: "list_agents".into(),
                arguments: serde_json::json!({}),
            }],
            reasoning_content: None,
        },
        Message::ToolResult {
            tool_use_id: "hosted-1".into(),
            content: "bob".into(),
            is_error: false,
        },
    ];
    assert_eq!(
        fresh_prompt(&messages),
        "Assistant: (tool call: list_agents {})\n\nTool result: bob"
    );
}

#[test]
fn fresh_prompt_prepends_the_system_text() {
    let messages = vec![
        Message::System {
            content: "be terse".into(),
        },
        Message::User {
            content: "hello".into(),
        },
        Message::Assistant {
            content: "hi".into(),
            tool_calls: vec![],
            reasoning_content: None,
        },
        Message::User {
            content: "again".into(),
        },
    ];
    let text = fresh_prompt(&messages);
    assert!(text.starts_with("be terse\n\n"), "{text}");
    assert!(text.contains("User: hello"));
    assert!(text.contains("Assistant: hi"));
    assert!(text.trim_end().ends_with("User: again"));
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

    /// Write an executable stub that stands in for `codex`.
    fn stub_bin(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join("codex-stub.sh");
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

    fn provider(bin: PathBuf, tweak: impl FnOnce(&mut Settings)) -> CodexCodeProvider {
        let mut settings = super::tests::settings();
        settings.bin = bin;
        tweak(&mut settings);
        CodexCodeProvider::new(
            settings,
            ProviderContext {
                config_path: PathBuf::from("/tmp/config.toml"),
                api_key_env: None,
                api_key_mask: None,
            },
        )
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

    /// Run one turn to completion, absorbing the fixture-only ETXTBSY race
    /// (a provider spawn failure surfaces as `Err`, a one-shot spawn
    /// failure as an `Error` event).
    async fn run_turn(p: &CodexCodeProvider, messages: &[Message]) -> Vec<ProviderEvent> {
        for _ in 0..50 {
            match p.complete_stream(messages, &[]).await {
                Ok(mut stream) => {
                    let evs = drain(&mut stream).await;
                    drop(stream);
                    let busy = matches!(
                        evs.first(),
                        Some(ProviderEvent::Error { message }) if message.contains("Text file busy")
                    );
                    if !busy {
                        return evs;
                    }
                }
                Err(e) if e.to_string().contains("Text file busy") => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("complete_stream failed: {e}"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("stub stayed busy");
    }

    /// Two turns on one stub conversation: the first leg is `exec`, the
    /// second `resume` — and the prompt rode stdin on both.
    #[tokio::test]
    async fn second_leg_resumes_the_thread_the_first_opened() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(
            dir.path(),
            r#"
resume=no
for a in "$@"; do [ "$a" = resume ] && resume=yes; done
if [ "$resume" = yes ]; then
  printf '{"type":"thread.started","thread_id":"tid-a"}\n'
  printf '{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"leg2"}}\n'
else
  printf '{"type":"thread.started","thread_id":"tid-a"}\n'
  printf '{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"leg1"}}\n'
fi
"#,
        );
        let p = provider(bin, |_| {});
        let evs = run_turn(&p, &[user("one")]).await;
        assert_eq!(super::tests::text_of(&evs), "leg1");
        assert_eq!(*p.resume_id.lock().await, Some("tid-a".into()));

        let history = vec![
            user("one"),
            Message::Assistant {
                content: "leg1".into(),
                tool_calls: vec![],
                reasoning_content: None,
            },
            user("two"),
        ];
        let evs = run_turn(&p, &history).await;
        assert_eq!(super::tests::text_of(&evs), "leg2");
    }

    #[tokio::test]
    async fn non_zero_exit_yields_one_error_then_done() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(
            dir.path(),
            "echo 'no rollout found for thread id x (code -32600)' >&2\nexit 1",
        );
        let p = provider(bin, |_| {});
        let evs = run_turn(&p, &[user("hi")]).await;
        assert_eq!(evs.len(), 2);
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message } if message.contains("no rollout found"))
        );
        assert!(matches!(evs[1], ProviderEvent::Done));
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
        // The dead thread was cleared, so the next turn starts fresh.
        assert!(p.resume_id.lock().await.is_none());
    }

    /// Only the last message, in one event, from the JSON lines of a run that
    /// got its prompt on stdin.
    #[tokio::test]
    async fn oneshot_delivers_only_the_last_message() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(
            dir.path(),
            r#"
prompt=$(cat)
printf '{"type":"thread.started","thread_id":"tid-a"}\n'
printf '{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"first"}}\n'
printf '{"type":"item.completed","item":{"id":"j","type":"agent_message","text":"got %s"}}\n' "$prompt"
"#,
        );
        let p = provider(bin, |s| s.transport = Transport::OneShot);
        let evs = run_turn(&p, &[user("hi")]).await;
        assert_eq!(evs.len(), 2, "{evs:?}");
        assert_eq!(super::tests::text_of(&evs), "got User: hi");
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        // Sessionless by design: no thread survives the one-shot leg.
        assert!(p.resume_id.lock().await.is_none());
        assert!(!p.capabilities().streaming);
    }

    #[tokio::test]
    async fn oneshot_without_a_reply_or_with_a_failed_run_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        for (body, want) in [
            ("cat >/dev/null", "no reply"),
            ("cat >/dev/null; echo boom >&2; exit 3", "boom"),
            (
                r#"cat >/dev/null
printf '{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"interim"}}\n'
echo boom >&2; exit 3"#,
                "boom",
            ),
        ] {
            let bin = stub_bin(dir.path(), body);
            let p = provider(bin, |s| s.transport = Transport::OneShot);
            let evs = run_turn(&p, &[user("hi")]).await;
            assert!(
                matches!(&evs[0], ProviderEvent::Error { message } if message.contains(want)),
                "{evs:?}"
            );
            assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        }
    }

    /// Codex reports with an `error` item also what does not stop it. Only
    /// a run that failed makes it an error of the turn, after the failure
    /// itself.
    #[tokio::test]
    async fn items_an_error_item_counts_only_when_the_run_fails() {
        let dir = tempfile::tempdir().unwrap();
        let lines = r#"cat >/dev/null
printf '{"type":"item.completed","item":{"id":"e","type":"error","message":"metadata not found"}}\n'
printf '{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"fine"}}\n'
"#;
        let p = provider(stub_bin(dir.path(), lines), |_| {});
        let evs = run_turn(&p, &[user("hi")]).await;
        assert_eq!(super::tests::text_of(&evs), "fine");
        assert_eq!(evs.len(), 2, "{evs:?}");

        let failing = format!(
            "{lines}printf '{{\"type\":\"turn.failed\",\"error\":{{\"message\":\"no quota\"}}}}\\n'\nexit 1"
        );
        let p = provider(stub_bin(dir.path(), &failing), |_| {});
        let evs = run_turn(&p, &[user("hi")]).await;
        let errors: Vec<&str> = evs
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::Error { message } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(errors, ["no quota", "metadata not found"]);
    }

    #[tokio::test]
    async fn eof_with_success_ends_the_turn_even_without_a_result_line() {
        let dir = tempfile::tempdir().unwrap();
        // No JSONL at all: codex's normal run shape ends at EOF.
        let bin = stub_bin(dir.path(), "# nothing on stdout");
        let p = provider(bin, |_| {});
        let evs = run_turn(&p, &[user("hi")]).await;
        assert!(evs.len() == 1 || evs.len() == 2, "{evs:?}");
        assert!(
            !evs.iter().any(|e| matches!(e, ProviderEvent::Error { .. })),
            "a successful EOF must not be an error: {evs:?}"
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        // EOF-with-success is also the items commit point: the watermark
        // advanced to the delivered history length.
        assert_eq!(*p.sent.lock().await, 1);
    }

    #[tokio::test]
    async fn a_failed_items_turn_leaves_the_watermarks_untouched_and_the_next_leg_resends() {
        let dir = tempfile::tempdir().unwrap();
        // The stub always fails its run (nonzero exit), so its turn can
        // never commit. Each prompt it reads from stdin is appended to an
        // absolute log path (`$LOG` is injected via the argv tail; the
        // child's cwd is the test process's, not `dir`), so the watermarked
        // re-send can be compared against what the first leg carried.
        let prompts_log = dir.path().join("prompts.log");
        let log_arg = prompts_log.to_str().unwrap().to_string();
        let bin = stub_bin(
            dir.path(),
            &format!(
                r#"
prompt=$(cat)
printf '%s\n' "$prompt" >> "{log_arg}"
echo 'no rollout found for thread id x (code -32600)' >&2
exit 1
"#,
                log_arg = log_arg
            ),
        );
        let p = provider(bin, |_| {});
        let evs = run_turn(&p, &[user("one")]).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message } if message.contains("no rollout found")),
            "{evs:?}"
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        // No commit happened: the sent watermark stayed at zero.
        assert_eq!(*p.sent.lock().await, 0);

        // The next turn still carries the whole conversation, not just the
        // delta, because the failed leg never advanced the watermark.
        let evs = run_turn(&p, &[user("one"), user("two")]).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message } if message.contains("no rollout found")),
            "{evs:?}"
        );
        assert_eq!(*p.sent.lock().await, 0);

        // Both legs carried flat, complete history: leg 1 just `one`, leg 2
        // `one` AND `two` — never a delta-only "two". (A prompt is itself
        // multi-line, so the log is compared whole, not line-by-line.)
        let prompts = std::fs::read_to_string(&prompts_log).unwrap();
        assert_eq!(prompts, "User: one\nUser: one\n\nUser: two\n");
    }

    // --- App-server mode ----------------------------------------------------
    //
    // The stub speaks JSON-RPC 2.0 over stdio: it answers `initialize`,
    // `thread/start`/`thread/resume` and `turn/start`, streaming two
    // notifications and a terminal one per turn.

    /// An app-server stub: `initialize` is answered, the thread request is
    /// answered with thread id `tid-j`, a `turn/start` streams the reply
    /// text and closes the turn. The stub appends its pid to a count file
    /// derived from its own path (`<stub>.spawns`) — no env var is needed:
    /// `spawn_app_server` passes no environment, by design.
    fn app_server_stub_bin(dir: &std::path::Path) -> PathBuf {
        stub_bin(
            dir,
            r#"
echo $$ >> "$0.spawns"
printf '%s\n' '{"jsonrpc":"2.0","id":0,"method":"initialize/reply"}' >/dev/null
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"hel"}}'
      printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"apple"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
  esac
done
"#,
        )
    }

    /// One app-server turn driven manually (run_turn re-spawns on Err, which
    /// would mask the failure shapes under test), absorbing the fixture-only
    /// ETXTBSY race the same way `run_turn` does.
    async fn run_app_turn(p: &CodexCodeProvider, messages: &[Message]) -> Vec<ProviderEvent> {
        for _ in 0..50 {
            match p.complete_stream(messages, &[]).await {
                Ok(mut stream) => {
                    let evs = drain(&mut stream).await;
                    drop(stream);
                    let busy = matches!(
                        evs.first(),
                        Some(ProviderEvent::Error { message }) if message.contains("Text file busy")
                    );
                    if !busy {
                        return evs;
                    }
                }
                Err(e) if e.to_string().contains("Text file busy") => {}
                // Link-level failures (spawn/initialize/timeout) surface
                // from `complete_stream` itself, before any event: shape
                // them like the events a mid-stream link error would be.
                Err(e) => {
                    return vec![
                        ProviderEvent::Error {
                            message: e.to_string(),
                        },
                        ProviderEvent::Done,
                    ]
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("stub stayed busy");
    }

    #[tokio::test]
    async fn appserver_stream_a_turn_in_token_deltas_and_records_the_thread() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("codex-stub.sh.spawns");
        let bin = app_server_stub_bin(dir.path());
        let p = provider(bin, |s| s.transport = Transport::AppServer);
        let evs = run_app_turn(&p, &[user("hi")]).await;
        // Token deltas first, the completed-item replay swallowed.
        assert_eq!(super::tests::text_of(&evs), "aphel");
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));
        // One child was spawned (and stays resident for the next turn).
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn appserver_a_dead_link_is_respawned_and_the_turn_retried() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("codex-stub.sh.spawns");
        let bin = app_server_stub_bin(dir.path());
        let p = provider(bin, |s| s.transport = Transport::AppServer);
        // Turn 1 opens the link (and records the thread).
        let evs = run_app_turn(&p, &[user("hi")]).await;
        assert_eq!(super::tests::text_of(&evs), "aphel");
        assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));

        // The child is killed behind the provider's back — the link's slot
        // still holds the corpse. (The stub exits instantly on stdin EOF,
        // but here the corpse is what the next turn must reap.)
        {
            let mut slot = p.server.lock().await;
            let mut server: AppServer = slot.take().expect("link recorded");
            assert!(server.child.try_wait().expect("wait probe").is_none());
            server.child.start_kill().expect("kill");
            // Reap it so the next `try_wait` sees the exit — the exact
            // state a `kill -9`ed child leaves behind between turns.
            while server.child.try_wait().expect("wait").is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            *slot = Some(server);
        }

        // Turn 2 must not fail with a broken pipe: the dead child is
        // reaped and a fresh one spawned (count 2), and the resume leg
        // (`thread/resume` to the fresh server, whose rollouts the real
        // codex persists) answers like the stub always does.
        let evs = run_app_turn(&p, &[user("hi"), user("again")]).await;
        assert_eq!(super::tests::text_of(&evs), "aphel");
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
    }

    #[tokio::test]
    async fn appserver_a_link_killed_after_reaping_still_fails_cleanly_when_unreopenable() {
        let dir = tempfile::tempdir().unwrap();
        // A stub whose `initialize` is never answered: every respawn hangs
        // until the deadline — the retry path must surface a clean error,
        // not a broken pipe and not a hang.
        let bin = stub_bin(
            dir.path(),
            r#"
while IFS= read -r line; do
  case "$line" in
    *"turn/start"*|*"thread/"*) ;; # never answered
  esac
done
"#,
        );
        let p = provider(bin, |s| {
            s.transport = Transport::AppServer;
            s.turn_timeout = Duration::from_secs(1);
        });
        // Turn 1: `initialize` never answers -> the link cannot be opened
        // at all -> the turn fails cleanly with a timeout.
        let evs = run_app_turn(&p, &[user("hi")]).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message } if message.contains("timed out"))
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
    }

    /// A failed items leg must leave the watermarks untouched — even when
    /// the leg streamed text before failing (partial delivery is still not
    /// a commit). The stub logs each prompt it read from stdin (absolute
    /// path: the child's cwd is the test process's, not `dir`), so the
    /// re-send can be compared against what leg 1 carried.
    #[tokio::test]
    async fn items_a_failed_leg_leaves_the_watermarks_untouched_and_the_next_leg_resends() {
        let dir = tempfile::tempdir().unwrap();
        // The stub logs the prompt it read from stdin (via an absolute
        // path — the child's cwd is the test process's, not `dir`), so
        // leg 2's payload can be compared against leg 1's.
        let prompts_log = dir.path().join("prompts.log");
        let log_arg = prompts_log.to_str().unwrap().to_string();
        let bin = stub_bin(
            dir.path(),
            &format!(
                r#"
prompt=$(cat)
printf '%s\n' "$prompt" >> "{log_arg}"
resume=no
for a in "$@"; do [ "$a" = resume ] && resume=yes; done
if [ "$resume" = yes ]; then
  printf '{{"type":"thread.started","thread_id":"tid-a"}}\n'
  printf '{{"type":"item.completed","item":{{"id":"i","type":"agent_message","text":"leg2"}}}}\n'
else
  printf '{{"type":"thread.started","thread_id":"tid-a"}}\n'
  printf '{{"type":"item.completed","item":{{"id":"i","type":"agent_message","text":"leg1"}}}}\n'
  echo "boom" >&2
  exit 3
fi
"#,
                log_arg = log_arg
            ),
        );
        let p = provider(bin, |_| {});
        let evs = run_turn(&p, &[user("one")]).await;
        // Deltas streamed before the failure still surface; the failure
        // (rc=3 with a stderr tail) ends the turn as an error.
        assert_eq!(super::tests::text_of(&evs), "leg1");
        assert!(
            matches!(&evs[1], ProviderEvent::Error { message } if message.contains("exit status: 3")),
            "{evs:?}"
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        // The failed leg did NOT commit — even though its text streamed:
        // the watermark is still at zero. (The thread id itself was
        // recorded before the failure and survives: rollout files live on
        // disk irrespective of the turn's outcome.)
        assert_eq!(*p.sent.lock().await, 0);

        // The next leg re-sends the FULL text (nothing was committed), not
        // only the delta `two` — while still resuming the thread codex
        // already opened (the stub emits `thread.started` again).
        let history = vec![user("one"), user("two")];
        let evs = run_turn(&p, &history).await;
        assert_eq!(super::tests::text_of(&evs), "leg2");
        assert_eq!(p.resume_id.lock().await.as_deref(), Some("tid-a"));
        assert_eq!(*p.sent.lock().await, 2);
        // Leg 2's payload: the whole undelivered history, flattened. (A
        // prompt is itself multi-line, so the log is compared whole.)
        let prompts = std::fs::read_to_string(&prompts_log).unwrap();
        assert_eq!(prompts, "User: one\none\n\ntwo\n");
    }

    /// The clean exit at EOF is the items commit point: the leg's watermark
    /// advance, so a subsequent resume carries only the turn that came
    /// after it.
    #[tokio::test]
    async fn items_a_committed_leg_advances_the_watermark() {
        let dir = tempfile::tempdir().unwrap();
        // The stub logs the prompt it read from stdin (via an absolute
        // path — the child's cwd is the test process's, not `dir`), so
        // leg 2's resume payload can be compared against leg 1's.
        let prompts_log = dir.path().join("prompts.log");
        let log_arg = prompts_log.to_str().unwrap().to_string();
        let bin = stub_bin(
            dir.path(),
            &format!(
                r#"
prompt=$(cat)
printf '%s\n' "$prompt" >> "{log_arg}"
resume=no
for a in "$@"; do [ "$a" = resume ] && resume=yes; done
if [ "$resume" = yes ]; then
  printf '{{"type":"thread.started","thread_id":"tid-a"}}\n'
  printf '{{"type":"item.completed","item":{{"id":"i","type":"agent_message","text":"leg2"}}}}\n'
else
  printf '{{"type":"thread.started","thread_id":"tid-a"}}\n'
  printf '{{"type":"item.completed","item":{{"id":"i","type":"agent_message","text":"leg1"}}}}\n'
fi
"#,
                log_arg = log_arg
            ),
        );
        let p = provider(bin, |_| {});
        let evs = run_turn(&p, &[user("one")]).await;
        assert_eq!(super::tests::text_of(&evs), "leg1");
        // The committed leg advanced the watermark to the history length.
        assert_eq!(*p.sent.lock().await, 1);

        let history = vec![
            user("one"),
            Message::Assistant {
                content: "leg1".into(),
                tool_calls: vec![],
                reasoning_content: None,
            },
            user("two"),
        ];
        let evs = run_turn(&p, &history).await;
        assert_eq!(super::tests::text_of(&evs), "leg2");
        assert_eq!(*p.sent.lock().await, 3);
        // The resume carried only the undelivered turn (`two`, raw — the
        // joined-by-blank-line user text), not the already-committed
        // `User: one`. (A prompt is itself multi-line, so the log is
        // compared whole.)
        let prompts = std::fs::read_to_string(&prompts_log).unwrap();
        assert_eq!(prompts, "User: one\ntwo\n");
    }

    /// Even with no items at all a rc=0 run ends the turn without an
    /// error — and still commits, so the next resume leg does not repeat
    /// this leg's (empty) delivery.
    #[tokio::test]
    async fn items_an_empty_clean_eof_leg_still_commits() {
        let dir = tempfile::tempdir().unwrap();
        // The stub logs the prompt it read from stdin (via an absolute
        // path — the child's cwd is the test process's, not `dir`), so
        // leg 2's resume payload can be compared against leg 1's.
        let prompts_log = dir.path().join("prompts.log");
        let log_arg = prompts_log.to_str().unwrap().to_string();
        let bin = stub_bin(
            dir.path(),
            &format!(
                r#"
prompt=$(cat)
printf '%s\n' "$prompt" >> "{log_arg}"
resume=no
for a in "$@"; do [ "$a" = resume ] && resume=yes; done
if [ "$resume" = yes ]; then
  printf '{{"type":"thread.started","thread_id":"tid-a"}}\n'
  printf '{{"type":"item.completed","item":{{"id":"i","type":"agent_message","text":"leg2"}}}}\n'
else
  printf '{{"type":"thread.started","thread_id":"tid-a"}}\n'
  : # nothing else on stdout — no items at all
fi
"#,
                log_arg = log_arg
            ),
        );
        let p = provider(bin, |_| {});
        let evs = run_turn(&p, &[user("one")]).await;
        assert!(evs.len() == 1 || evs.len() == 2, "{evs:?}");
        assert!(
            !evs.iter().any(|e| matches!(e, ProviderEvent::Error { .. })),
            "a successful EOF must not be an error: {evs:?}"
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert_eq!(*p.sent.lock().await, 1);

        let history = vec![user("one"), user("two")];
        let evs = run_turn(&p, &history).await;
        assert_eq!(super::tests::text_of(&evs), "leg2");
        assert_eq!(*p.sent.lock().await, 2);
        // The (empty) delivery still committed: the resume carries only
        // the undelivered turn (`two`, raw — the joined user text). (A
        // prompt is itself multi-line, so the log is compared whole.)
        let prompts = std::fs::read_to_string(&prompts_log).unwrap();
        assert_eq!(prompts, "User: one\ntwo\n");
    }

    #[tokio::test]
    async fn resume_not_found_in_app_server_session_lost_clears_the_thread() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(
            dir.path(),
            r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/resume"'*)
      printf '{"id":%s,"error":{"code":-32600,"message":"thread/resume failed: no rollout found for thread id 00000000 (code -32600)"}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"apple"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
  esac
done
"#,
        );
        let p = provider(bin, |s| s.transport = Transport::AppServer);
        // Turn 1 opens the link and records the thread.
        let _ = run_app_turn(&p, &[user("hi")]).await;
        assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));

        // The next leg hits the server's session-lost signature: the
        // recorded id is dropped (the next turn re-enters fresh — its
        // `thread/start` answers `tid-j` again) and the failure surfaces.
        let history = vec![
            user("hi"),
            Message::Assistant {
                content: "apple".into(),
                tool_calls: vec![],
                reasoning_content: None,
            },
            user("again"),
        ];
        let evs = run_app_turn(&p, &history).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message }
                if message.contains("session lost") && message.contains("no rollout found")),
            "{evs:?}"
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert!(p.resume_id.lock().await.is_none());
    }

    /// A matched refusal — codex answers `turn/start` with a JSON-RPC
    /// error — is a definitive no: no turn runs, the stream is queue-clean
    /// and the resident link (app-server's whole point) is kept and serves
    /// the next turn. The thread IS cleared (the turn never committed), so
    /// the next leg re-sends the full text via a fresh `thread/start`.
    #[tokio::test]
    async fn appserver_a_matched_refusal_keeps_the_link_and_the_next_turn_resends() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("codex-stub.sh.spawns");
        // The first `turn/start` is answered with an error (the refusal);
        // later `turn/start`s complete. The refusal is keyed on a
        // persistent turn-count file (the link is kept, so no respawn
        // separates the legs — `$0.spawns` would only ever show 1). The
        // thread request is answered the same on every leg, so the
        // refusal clears only agent-cli's own recorded id (leg 2
        // re-enters with `thread/start`).
        let bin = stub_bin(
            dir.path(),
            r#"
echo $$ >> "$0.spawns"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      printf '%s\n' t >> "$0.turns"
      if [ "$(wc -l < "$0.turns" | tr -d ' ')" -eq 1 ]; then
        printf '{"id":%s,"error":{"code":-32600,"message":"turn/start failed: no such model"}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      else
        printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ok"}}'
        printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      fi
      ;;
  esac
done
"#,
        );
        let p = provider(bin, |s| s.transport = Transport::AppServer);
        let evs = run_app_turn(&p, &[user("hi")]).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message }
                if message.contains("turn/start failed") && message.contains("no such model")),
            "{evs:?}"
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        // Not committed: the watermarks stay at zero and the thread id is
        // cleared for the next leg's re-send.
        assert!(p.resume_id.lock().await.is_none());
        assert_eq!(*p.sent.lock().await, 0);

        // Kept means kept: the SAME resident child serves the next turn
        // (no respawn — spawn count stays 1).
        let history = vec![user("hi"), user("again")];
        let evs = run_app_turn(&p, &history).await;
        assert_eq!(super::tests::text_of(&evs), "ok");
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
        // The committed leg advanced the watermark to the history length.
        assert_eq!(*p.sent.lock().await, 2);
    }

    #[tokio::test]
    async fn appserver_identical_delta_chunks_repeat_and_completed_replays_stay_swallowed() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(
            dir.path(),
            r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      # The same chunk three times: dropping consecutive duplicates would
      # truncate the reply. The completed replays ride along — the deltas
      # already marked the item, and the second is a repeat reply, so
      # emitting either whole text again would duplicate the reply.
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
      printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"ap"}}}'
      printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"ap"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      ;;
  esac
done
"#,
        );
        let p = provider(bin, |s| s.transport = Transport::AppServer);
        let evs = run_app_turn(&p, &[user("hi")]).await;
        assert_eq!(super::tests::text_of(&evs), "apapap");
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));
    }

    #[tokio::test]
    async fn appserver_an_out_of_order_answer_fails_the_turn_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("codex-stub.sh.spawns");
        // `turn/start` is answered for with the NEXT id — a protocol
        // violation that surfaces instead of misattributing answers. An
        // unresolvable wait (the answer could belong to any pending call)
        // drops the link like the timeout: the server-side state is
        // unknowable, so the child is killed and the thread cleared.
        let bin = stub_bin(
            dir.path(),
            r#"
echo $$ >> "$0.spawns"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
      if [ "$(wc -l < "$0.spawns" | tr -d ' ')" -ge 2 ]; then
        printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$id"
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ok"}}'
        printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      else
        printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' $((id+1))
      fi
      ;;
  esac
done
"#,
        );
        let p = provider(bin, |s| s.transport = Transport::AppServer);
        let evs = run_app_turn(&p, &[user("hi")]).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message }
                if message.contains("out-of-order answer") && message.contains("turn/start failed")),
            "{evs:?}"
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert!(p.resume_id.lock().await.is_none());
        assert!(p.server.lock().await.is_none());
        assert_eq!(*p.sent.lock().await, 0);

        // The next turn respawns and completes on the fresh child; the
        // committed leg advances the watermark.
        let evs = run_app_turn(&p, &[user("again")]).await;
        assert_eq!(super::tests::text_of(&evs), "ok");
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
        assert_eq!(*p.sent.lock().await, 1);
    }

    #[tokio::test]
    async fn appserver_a_turn_start_timeout_drops_the_link_and_the_next_turn_respawns() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("codex-stub.sh.spawns");
        // The first `turn/start` is never answered: the rpc deadline fires
        // while waiting for it and the turn fails. A wait without an answer
        // leaves the server-side state unknowable (the turn codex may have
        // accepted could still be running — an orphan whose late
        // notifications would pollute the *next* turn), so the link is
        // dropped (killing any orphan with it) and the thread cleared. The
        // next turn respawns (spawn count 2) and completes on the fresh
        // child.
        let bin = stub_bin(
            dir.path(),
            r#"
echo $$ >> "$0.spawns"
n=0
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      # The counter persists across children (`echo $$` in the shell is
      # per-child): leg 1 kills its child, so leg 2 counts via a file.
      printf '%s\n' t >> "$0.turns"
      if [ "$(wc -l < "$0.turns" | tr -d ' ')" -ge 2 ]; then
        printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"hel"}}'
        printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      fi
      ;;
    *'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
  esac
done
"#,
        );
        let p = provider(bin, |s| {
            s.transport = Transport::AppServer;
            s.turn_timeout = Duration::from_secs(1);
        });
        let evs = run_app_turn(&p, &[user("hi")]).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message }
                if message.contains("turn/start failed")
                    && message.contains("timed out waiting for turn/start")),
            "{evs:?}"
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert!(p.resume_id.lock().await.is_none());
        // The link was dropped with the failed turn, and the watermarks
        // did not advance without a commit.
        assert!(p.server.lock().await.is_none());
        assert_eq!(*p.sent.lock().await, 0);

        // The next turn respawns (spawn count 2) and completes on the
        // fresh child, recording the thread from its answer.
        let evs = run_app_turn(&p, &[user("hi"), user("again")]).await;
        assert_eq!(super::tests::text_of(&evs), "aphel");
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));
        // The committed leg advanced the watermark to the history length.
        assert_eq!(*p.sent.lock().await, 2);
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
    }

    #[tokio::test]
    async fn appserver_a_child_lost_before_the_turn_start_answer_surfaces_an_eof_error() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("codex-stub.sh.spawns");
        // The first child answers the thread leg, then dies before answering
        // `turn/start`: the answer wait ends at EOF and must say so. The
        // corpse lingers in the slot; the next turn reaps it, respawns
        // (spawn count becomes 2) and the fresh child serves that turn to
        // completion. Keyed on the spawn log (2 lines = second child), not
        // the prompt text — the plan folds the system preamble into it.
        let bin = stub_bin(
            dir.path(),
            r#"
echo $$ >> "$0.spawns"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      if [ "$(wc -l < "$0.spawns" | tr -d ' ')" -ge 2 ]; then
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"hel"}}'
        printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
        printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      else
        exit 0 # first child dies without answering
      fi
      ;;
  esac
done
"#,
        );
        let p = provider(bin, |s| s.transport = Transport::AppServer);
        let evs = run_app_turn(&p, &[user("hi")]).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message }
                if message.contains("turn/start failed") && message.contains("stdout EOF")),
            "{evs:?}"
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert!(p.resume_id.lock().await.is_none());

        // The dead link is gone for good, not kept: the next turn runs on a
        // fresh child (spawn count 2) and completes normally.
        let evs = run_app_turn(&p, &[user("again")]).await;
        assert_eq!(super::tests::text_of(&evs), "aphel");
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
    }

    #[tokio::test]
    async fn appserver_a_mid_turn_timeout_drops_the_link_and_clears_the_thread() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(
            dir.path(),
            r#"
echo $$ >> "$0.spawns"
n=0
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      n=$((n+1))
      printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      # Turn 1 completes; turn 2's answer is its last word — no notification
      # ever follows, so the turn can only end at the driver's deadline.
      if [ "$n" -eq 1 ]; then
        printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"apple"}}}'
        printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      fi
      ;;
  esac
done
"#,
        );
        let p = provider(bin, |s| {
            s.transport = Transport::AppServer;
            s.turn_timeout = Duration::from_secs(1);
        });
        // Turn 1 completes and records the thread.
        let evs = run_app_turn(&p, &[user("hi")]).await;
        assert_eq!(super::tests::text_of(&evs), "apple");
        assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));

        // Turn 2: the notifications never come — the mid-turn deadline
        // fires, the link is dropped (its child dies) and the thread is
        // cleared (its state is unknown), so nothing stale survives.
        let history = vec![
            user("hi"),
            Message::Assistant {
                content: "apple".into(),
                tool_calls: vec![],
                reasoning_content: None,
            },
            user("again"),
        ];
        let evs = run_app_turn(&p, &history).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message }
                if message.contains("turn timed out")
                    && message.contains("no terminal state within")),
            "{evs:?}"
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert!(p.resume_id.lock().await.is_none());
        assert!(p.server.lock().await.is_none());
    }

    #[tokio::test]
    async fn appserver_a_mid_turn_malformed_line_drops_the_link_and_the_next_turn_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("codex-stub.sh.spawns");
        let bin = stub_bin(
            dir.path(),
            r#"
echo $$ >> "$0.spawns"
n=0
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      n=$((n+1))
      printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      # Turn 2 rides one unparsable line ahead of its notifications: a
      # diagnostics line on stdout corrupts the JSON stream.
      if [ "$n" -eq 2 ]; then
        printf '%s\n' 'this is not json'
      fi
      printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"apple"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      ;;
  esac
done
"#,
        );
        let p = provider(bin, |s| s.transport = Transport::AppServer);
        // Turn 1 completes and records the thread.
        let _ = run_app_turn(&p, &[user("hi")]).await;
        assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));

        // Turn 2: the unparsable line ends the stream — the link is
        // dropped, but the recorded thread survives (rollout files live
        // on disk, so the next link resumes this thread).
        let evs = run_app_turn(&p, &[user("hi"), user("again")]).await;
        assert!(
            matches!(&evs[0], ProviderEvent::Error { message }
                if message.contains("unparsable line")),
            "{evs:?}"
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert!(p.server.lock().await.is_none());
        assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));

        // Turn 3 re-opens the link and completes normally.
        let history = vec![user("hi"), user("again"), user("still here")];
        let evs = run_app_turn(&p, &history).await;
        assert_eq!(super::tests::text_of(&evs), "apple");
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
    }

    #[tokio::test]
    async fn appserver_a_mid_turn_eof_keeps_the_recorded_thread() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(
            dir.path(),
            r#"
echo $$ >> "$0.spawns"
n=0
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      printf '{"id":%s,"result":{"thread":{"id":"tid-j"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      ;;
    *'"method":"turn/start"'*)
      n=$((n+1))
      printf '{"id":%s,"result":{"turn":{"id":"t"}}}\n' "$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')"
      if [ "$n" -eq 2 ]; then
        # One delta, then the child is gone: stdout EOF kills the stream.
        printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"ap"}}'
        exit 0
      fi
      printf '%s\n' '{"method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"apple"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"turn":{"status":"completed"}}}'
      ;;
  esac
done
"#,
        );
        let p = provider(bin, |s| s.transport = Transport::AppServer);
        // Turn 1 completes and records the thread.
        let _ = run_app_turn(&p, &[user("hi")]).await;
        assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));

        // Turn 2: one delta, then the link dies mid-turn.
        let evs = run_app_turn(&p, &[user("hi"), user("again")]).await;
        assert_eq!(super::tests::text_of(&evs), "ap");
        assert!(
            matches!(&evs[1], ProviderEvent::Error { message }
                if message.contains("app-server link lost mid-turn")),
            "{evs:?}"
        );
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        // The recorded thread survives the lost link: rollouts persist on
        // disk, so a respawned link resumes this thread.
        assert_eq!(*p.resume_id.lock().await, Some("tid-j".into()));
        assert!(p.server.lock().await.is_none());
    }

    // --- App-server scenarios -----------------------------------------------

    /// An app-server stand-in in the shapes of codex-cli 0.167.0. `cases` are
    /// `case` arms tried before the ordinary behaviour, which is one text
    /// `ok<n>` per turn. Turns are numbered `t1`, `t2`, … per child. Every
    /// line received goes to `<stub>.log`, every start to `<stub>.spawns`.
    fn scenario(dir: &Path, cases: &str) -> PathBuf {
        let head = r#"
echo "$@" >> "$0.spawns"
n=0
say() { printf '%s\n' "$1"; }
started() { say '{"id":'$id',"result":{"turn":{"id":"t'$n'","status":"inProgress"}}}'; }
text() { say '{"method":"item/agentMessage/delta","params":{"threadId":"tid-j","turnId":"t'$1'","itemId":"m'$1'","delta":"'$2'"}}'; }
call() { say '{"id":'$1',"method":"item/tool/call","params":{"threadId":"tid-j","turnId":"t'$2'","callId":"c'$1'","namespace":"agent_cli","tool":"'$3'","arguments":{"n":'$1'}}}'; }
ended() { say '{"method":"turn/completed","params":{"threadId":"tid-j","turn":{"id":"t'$1'","status":"'$2'","error":'"${3:-null}"'}}}'; }
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$0.log"
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$line" in *'"method":"turn/start"'*) n=$((n+1));; esac
  case "$line" in
"#;
        let tail = r#"
    *'"method":"initialize"'*) say '{"id":'$id',"result":{}}' ;;
    *'"method":"thread/'*) say '{"id":'$id',"result":{"thread":{"id":"tid-j"}}}' ;;
    *'"method":"turn/start"'*) started; text $n ok$n; ended $n completed ;;
  esac
done
"#;
        stub_bin(dir, &format!("{head}{cases}{tail}"))
    }

    /// What the stand-in received, in order.
    fn received(dir: &Path) -> Vec<Value> {
        std::fs::read_to_string(dir.join("codex-stub.sh.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn received_of(dir: &Path, method: &str) -> Vec<Value> {
        let mut all = received(dir);
        all.retain(|m| m["method"] == method);
        all
    }

    fn prompts(dir: &Path) -> Vec<String> {
        received_of(dir, "turn/start")
            .iter()
            .map(|m| m["params"]["input"][0]["text"].as_str().unwrap().into())
            .collect()
    }

    fn spawns(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("codex-stub.sh.spawns"))
            .unwrap()
            .lines()
            .count()
    }

    fn errors_of(evs: &[ProviderEvent]) -> Vec<String> {
        evs.iter()
            .filter_map(|e| match e {
                ProviderEvent::Error { message } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    fn assert_answered(evs: &[ProviderEvent], text: &str) {
        assert_eq!(super::tests::text_of(evs), text, "{evs:?}");
        assert!(errors_of(evs).is_empty(), "{evs:?}");
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
    }

    fn app_server(dir: &Path, cases: &str) -> CodexCodeProvider {
        provider(scenario(dir, cases), |s| s.transport = Transport::AppServer)
    }

    #[tokio::test]
    async fn appserver_requests_carry_what_the_settings_say() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(dir.path(), "");
        assert!(p.capabilities().streaming);
        assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
        assert_answered(&run_app_turn(&p, &[user("a"), user("b")]).await, "ok2");

        let init = &received_of(dir.path(), "initialize")[0]["params"];
        assert_eq!(init["clientInfo"]["name"], "agent-cli");
        assert!(init.get("capabilities").is_none(), "{init}");
        assert_eq!(received_of(dir.path(), "initialized").len(), 1);
        let start = &received_of(dir.path(), "thread/start")[0]["params"];
        assert_eq!(start["approvalPolicy"], "never");
        assert_eq!(start["sandbox"], "workspace-write");
        assert!(start.get("runtimeWorkspaceRoots").is_none(), "{start}");
        let resume = &received_of(dir.path(), "thread/resume")[0]["params"];
        assert_eq!(resume["threadId"], "tid-j");
        assert_eq!(resume["approvalPolicy"], "never");
        assert_eq!(resume["excludeTurns"], true);
        assert_eq!(prompts(dir.path()), ["User: a", "b"]);
        assert_eq!(spawns(dir.path()), 1);

        // `add_dir` needs the experimental part of the protocol, and
        // `extra_args` go on the command line.
        let dir = tempfile::tempdir().unwrap();
        let p = provider(scenario(dir.path(), ""), |s| {
            s.transport = Transport::AppServer;
            s.add_dir = vec!["/abs".into()];
            s.extra_args = vec!["-c".into(), "a=b".into()];
        });
        assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
        let init = &received_of(dir.path(), "initialize")[0]["params"];
        assert_eq!(init["capabilities"]["experimentalApi"], true);
        let start = &received_of(dir.path(), "thread/start")[0]["params"];
        assert_eq!(start["runtimeWorkspaceRoots"][1], "/abs");
        let argv = std::fs::read_to_string(dir.path().join("codex-stub.sh.spawns")).unwrap();
        assert_eq!(argv.trim(), "app-server --listen stdio:// -c a=b");
    }

    /// A failed turn says so twice, with `error` and with `turn/completed`.
    /// It is one error, and nothing of it is left to end the next turn.
    #[tokio::test]
    async fn appserver_a_failed_turn_ends_once_and_the_next_one_is_whole() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*FAIL*)
      started
      say '{"method":"error","params":{"threadId":"tid-j","turnId":"t'$n'","willRetry":false,"error":{"message":"no quota"}}}'
      ended $n failed '{"message":"no quota"}' ;;
"#,
        );
        let evs = run_app_turn(&p, &[user("FAIL")]).await;
        let errors = errors_of(&evs);
        assert_eq!(errors.len(), 1, "{evs:?}");
        assert!(errors[0].contains("no quota"), "{evs:?}");
        assert!(matches!(evs.last(), Some(ProviderEvent::Done)));
        for turn in 2..4 {
            let evs = run_app_turn(&p, &[user("a"), user("b"), user("c"), user("d")][..turn]).await;
            assert_answered(&evs, &format!("ok{turn}"));
        }
        assert_eq!(spawns(dir.path()), 1);
    }

    #[tokio::test]
    async fn appserver_messages_of_other_turns_and_threads_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"thread/start"'*)
      ended 1 completed
      say '{"id":'$id',"result":{"thread":{"id":"tid-j"}}}' ;;
    *'"method":"turn/start"'*)
      text 0 old
      ended 0 completed
      started
      say '{"method":"item/agentMessage/delta","params":{"threadId":"other","turnId":"t1","itemId":"x","delta":"foreign"}}'
      say '{"method":"error","params":{"threadId":"other","turnId":"t9","willRetry":false,"error":{"message":"foreign"}}}'
      say '{"method":"turn/completed","params":{"threadId":"other","turn":{"id":"t9","status":"failed"}}}'
      ended 0 failed
      text 1 mine
      ended 1 completed ;;
"#,
        );
        assert_answered(&run_app_turn(&p, &[user("a")]).await, "mine");
    }

    #[tokio::test]
    async fn appserver_an_announced_retry_does_not_fail_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*)
      started
      say '{"method":"error","params":{"threadId":"tid-j","turnId":"t1","willRetry":true,"error":{"message":"Reconnecting"}}}'
      say '{"method":"warning","params":{"threadId":"tid-j","message":"slow"}}'
      text 1 fine
      ended 1 completed ;;
"#,
        );
        assert_answered(&run_app_turn(&p, &[user("a")]).await, "fine");
    }

    /// The late answer dies with the link; it would otherwise shift every
    /// later answer by one.
    #[tokio::test]
    async fn appserver_a_thread_start_timeout_drops_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let bin = scenario(
            dir.path(),
            r#"
    *'"method":"thread/start"'*)
      [ "$(wc -l < "$0.spawns")" -eq 1 ] && sleep 3
      say '{"id":'$id',"result":{"thread":{"id":"tid-j"}}}' ;;
"#,
        );
        let p = provider(bin, |s| {
            s.transport = Transport::AppServer;
            s.turn_timeout = Duration::from_secs(2);
        });
        let evs = run_app_turn(&p, &[user("a")]).await;
        assert!(errors_of(&evs)[0].contains("timed out waiting for thread/start"));
        assert!(p.server.lock().await.is_none());
        assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
        assert_eq!(spawns(dir.path()), 2);
    }

    /// Dropping the stream is how the agent cancels.
    #[tokio::test]
    async fn appserver_a_cancelled_turn_is_interrupted_and_the_next_one_is_separate() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*SLOW*) started; text $n begun ;;
    *'"method":"turn/interrupt"'*)
      text $n late
      say '{"id":'$id',"result":{}}'
      ended $n interrupted ;;
"#,
        );
        assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
        {
            let history = [user("a"), user("SLOW")];
            let mut stream = open(&p, &history, &[]).await;
            let first = stream.next().await;
            assert!(matches!(first, Some(ProviderEvent::Text { delta }) if delta == "begun"));
        }
        let history = [user("a"), user("SLOW"), user("c")];
        assert_answered(&run_app_turn(&p, &history).await, "ok3");
        let stop = received_of(dir.path(), "turn/interrupt");
        assert_eq!(stop.len(), 1);
        assert_eq!(stop[0]["params"], json!({"threadId":"tid-j","turnId":"t2"}));
        // The same child, the same thread, and only the new text.
        assert_eq!(spawns(dir.path()), 1);
        assert_eq!(prompts(dir.path()), ["User: a", "SLOW", "c"]);
    }

    #[tokio::test]
    async fn appserver_a_cancelled_turn_that_does_not_end_costs_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*SLOW*) started; text $n begun ;;
    *'"method":"turn/interrupt"'*) say '{"id":'$id',"result":{}}' ;;
"#,
        );
        {
            let history = [user("SLOW")];
            let mut stream = open(&p, &history, &[]).await;
            assert!(stream.next().await.is_some());
        }
        assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
        assert_eq!(received_of(dir.path(), "turn/interrupt").len(), 1);
        assert_eq!(spawns(dir.path()), 2);
    }

    /// Without the turn's id nothing can be stopped, so the child goes.
    #[tokio::test]
    async fn appserver_a_cancel_before_the_turn_start_answer_drops_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(dir.path(), r#"    *'"method":"turn/start"'*SLOW*) ;;"#);
        {
            let history = [user("SLOW")];
            let mut stream = open(&p, &history, &[]).await;
            let sent = async {
                while received_of(dir.path(), "turn/start").is_empty() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::select! {
                ev = stream.next() => panic!("{ev:?}"),
                _ = sent => {}
            }
        }
        assert!(p.server.lock().await.is_none());
        assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
    }

    /// Every request is answered under its own id, whose numbering overlaps
    /// ours, and shows as a line of the answer, not as an error.
    #[tokio::test]
    async fn appserver_server_requests_are_refused_and_the_turn_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let methods = [
            "item/commandExecution/requestApproval",
            "item/fileChange/requestApproval",
            "item/permissions/requestApproval",
            "item/tool/requestUserInput",
            "mcpServer/elicitation/request",
            "item/tool/call",
            "applyPatchApproval",
            "execCommandApproval",
            "item/new/thing",
        ];
        let mut cases =
            String::from("    *'\"method\":\"turn/start\"'*)\n started\n text 1 before\n");
        for (id, method) in methods.iter().enumerate() {
            // Waits for the answer before it goes on, as codex does.
            cases.push_str(&format!(
                "say '{{\"id\":{id},\"method\":\"{method}\",\"params\":{{\"threadId\":\"tid-j\"}}}}'\n\
                 IFS= read -r line; printf '%s\\n' \"$line\" >> \"$0.log\"\n"
            ));
        }
        cases.push_str("text 1 after\n ended 1 completed ;;\n");
        let p = app_server(dir.path(), &cases);
        let evs = run_app_turn(&p, &[user("a")]).await;
        assert!(errors_of(&evs).is_empty(), "{evs:?}");
        let text = super::tests::text_of(&evs);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), methods.len() + 2, "{text}");
        assert_eq!((lines[0], lines[lines.len() - 1]), ("before", "after"));
        assert!(lines[1..=8].iter().all(|l| l.contains("refused")), "{text}");
        assert!(lines[9].contains("item/new/thing"), "{text}");

        let answers: Vec<Value> = received(dir.path())
            .into_iter()
            .filter(|m| m.get("method").is_none())
            .collect();
        assert_eq!(answers.len(), methods.len());
        for (id, (answer, method)) in answers.iter().zip(methods).enumerate() {
            assert_eq!(answer["id"], id);
            match refusal(method, &Value::Null).0 {
                Ok(result) => assert_eq!(answer["result"], result, "{method}"),
                Err(error) => assert_eq!(answer["error"], error, "{method}"),
            }
        }
    }

    #[tokio::test]
    async fn appserver_a_request_during_thread_start_is_answered() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"thread/start"'*)
      say '{"id":"q-1","method":"mcpServer/elicitation/request","params":{"message":"sign in"}}'
      IFS= read -r answer; printf '%s\n' "$answer" >> "$0.log"
      say '{"id":'$id',"result":{"thread":{"id":"tid-j"}}}' ;;
"#,
        );
        let evs = run_app_turn(&p, &[user("a")]).await;
        assert!(errors_of(&evs).is_empty(), "{evs:?}");
        let text = super::tests::text_of(&evs);
        assert!(
            text.contains("sign in") && text.ends_with("\nok1"),
            "{text}"
        );
        let answer = received(dir.path())
            .into_iter()
            .find(|m| m["id"] == "q-1")
            .unwrap();
        assert_eq!(answer["result"]["action"], "decline");
    }

    #[tokio::test]
    async fn appserver_an_unknown_method_or_a_failed_start_names_the_way_back() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"thread/start"'*)
      say '{"id":'$id',"error":{"code":-32600,"message":"Invalid request: unknown variant `thread/start`, expected one of `initialize`"}}' ;;
"#,
        );
        let errors = errors_of(&run_app_turn(&p, &[user("a")]).await);
        assert!(
            errors[0].contains("does not know thread/start"),
            "{errors:?}"
        );
        assert!(errors[0].contains("transport = \"items\""), "{errors:?}");
        // The mode is not changed behind the user's back.
        assert_eq!(p.settings.transport, Transport::AppServer);

        // A bad value of a parameter reads alike and is something else.
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"thread/start"'*)
      say '{"id":'$id',"error":{"code":-32600,"message":"Invalid request: unknown variant `bogus`, expected one of `read-only`"}}' ;;
"#,
        );
        let errors = errors_of(&run_app_turn(&p, &[user("a")]).await);
        assert!(errors[0].contains("bogus"), "{errors:?}");
        assert!(!errors[0].contains("way back"), "{errors:?}");

        // A codex without the subcommand.
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(dir.path(), "echo 'unrecognized subcommand' >&2\nexit 2");
        let p = provider(bin, |s| {
            s.transport = Transport::AppServer;
            s.app_server = true;
        });
        let errors = errors_of(&run_app_turn(&p, &[user("a")]).await);
        assert!(errors[0].contains("could not be started"), "{errors:?}");
        assert!(errors[0].contains("unrecognized subcommand"), "{errors:?}");
        assert!(
            errors[0].contains("transport = \"items\" and remove app_server = true"),
            "{errors:?}"
        );
    }

    /// `turn/start` has words of its own for a thread that is gone.
    #[tokio::test]
    async fn appserver_a_thread_lost_at_turn_start_is_started_anew() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*LOST*)
      say '{"id":'$id',"error":{"code":-32600,"message":"thread not found: tid-j"}}' ;;
"#,
        );
        assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
        let history = [user("a"), user("LOST")];
        let errors = errors_of(&run_app_turn(&p, &history).await);
        assert!(errors[0].contains("session lost"), "{errors:?}");
        assert_answered(&run_app_turn(&p, &[user("a"), user("b")]).await, "ok3");
        assert_eq!(received_of(dir.path(), "thread/start").len(), 2);
        assert_eq!(prompts(dir.path())[2], "User: a\n\nUser: b");
    }

    /// `/clear`: the next prompt opens a new thread on a new child.
    #[tokio::test]
    async fn appserver_a_reset_starts_a_new_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(dir.path(), "");
        assert_answered(&run_app_turn(&p, &[user("a")]).await, "ok1");
        p.reset_conversation().await;
        assert!(p.resume_id.lock().await.is_none());
        assert!(p.server.lock().await.is_none());
        assert_eq!(*p.sent.lock().await, 0);
        assert_answered(&run_app_turn(&p, &[user("new")]).await, "ok1");
        assert_eq!(received_of(dir.path(), "thread/start").len(), 2);
        assert!(received_of(dir.path(), "thread/resume").is_empty());
        assert_eq!(prompts(dir.path()), ["User: a", "User: new"]);
        assert_eq!(spawns(dir.path()), 2);
    }

    /// A history shorter than what was sent has nothing new for the thread:
    /// the conversation is sent whole to a new one, never an empty text.
    #[tokio::test]
    async fn an_empty_prompt_is_never_sent() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(dir.path(), "");
        assert_answered(&run_app_turn(&p, &[user("a"), user("b")]).await, "ok1");
        assert_answered(&run_app_turn(&p, &[user("new")]).await, "ok2");
        assert_eq!(prompts(dir.path())[1], "User: new");
        assert_eq!(received_of(dir.path(), "thread/start").len(), 2);

        let evs = run_app_turn(&p, &[]).await;
        assert!(errors_of(&evs)[0].contains("nothing to send"), "{evs:?}");
        assert_eq!(prompts(dir.path()).len(), 2);
    }

    #[tokio::test]
    async fn messages_of_one_turn_do_not_run_together() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*)
      started
      text 1 Hel; text 1 lo
      say '{"method":"item/completed","params":{"threadId":"tid-j","turnId":"t1","item":{"id":"m1","type":"agentMessage","text":"Hello"}}}'
      say '{"method":"item/completed","params":{"threadId":"tid-j","turnId":"t1","item":{"id":"m2","type":"agentMessage","text":"FINAL"}}}'
      ended 1 completed ;;
"#,
        );
        assert_answered(&run_app_turn(&p, &[user("a")]).await, "Hello\n\nFINAL");

        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(
            dir.path(),
            r#"cat > /dev/null
printf '%s\n' '{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"Hello"}}'
printf '%s\n' '{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"FINAL"}}'"#,
        );
        let p = provider(bin, |_| {});
        assert_answered(&run_turn(&p, &[user("a")]).await, "Hello\n\nFINAL");
    }

    // --- Tools of agent-cli -------------------------------------------------

    fn specs(names: &[&str]) -> Vec<ToolSpec> {
        names
            .iter()
            .map(|name| ToolSpec {
                name: name.to_string(),
                description: format!("Does {name}."),
                schema: json!({ "type": "object" }),
            })
            .collect()
    }

    fn agent_specs() -> Vec<ToolSpec> {
        specs(&["bash", "list_agents", "send_to", "stop_agent"])
    }

    /// The stream of a turn with tools. The first turn of a test also takes
    /// the fixture's ETXTBSY race.
    async fn open<'a>(
        p: &'a CodexCodeProvider,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> EventStream<'a> {
        for _ in 0..50 {
            match p.complete_stream(messages, tools).await {
                Ok(stream) => return stream,
                Err(e) if e.to_string().contains("Text file busy") => {}
                Err(e) => panic!("{e}"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("stub stayed busy");
    }

    async fn within<T>(what: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(20), what)
            .await
            .expect("it happens in time")
    }

    type Reply = oneshot::Sender<HostedResult>;

    /// The next event, which has to be a call: its name, `n` of its
    /// arguments and where the result goes.
    async fn next_call(stream: &mut EventStream<'_>) -> (String, u64, Reply) {
        match within(stream.next()).await {
            Some(ProviderEvent::HostedCall { name, args, reply }) => {
                (name, args["n"].as_u64().unwrap(), reply)
            }
            other => panic!("expected a call, got {other:?}"),
        }
    }

    async fn next_text(stream: &mut EventStream<'_>) -> String {
        match within(stream.next()).await {
            Some(ProviderEvent::Text { delta }) => delta,
            other => panic!("expected text, got {other:?}"),
        }
    }

    fn result(text: &str) -> HostedResult {
        HostedResult {
            content: text.into(),
            is_error: false,
        }
    }

    /// The answers the stand-in got, by request id, in their order.
    fn answers(dir: &Path) -> Vec<(u64, Value)> {
        received(dir)
            .into_iter()
            .filter(|m| m.get("method").is_none())
            .map(|m| (m["id"].as_u64().unwrap(), m["result"].clone()))
            .collect()
    }

    fn failed(answer: &Value) -> bool {
        answer["success"] == false
    }

    #[tokio::test]
    async fn a_tool_call_is_run_by_agent_cli_and_answered_once() {
        let dir = tempfile::tempdir().unwrap();
        // The call can overtake the answer to the `turn/start`.
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*CALL*) text $n before; call 70 $n send_to; started ;;
    *'"id":70,'*'"result"'*) text $n after; ended $n completed ;;
"#,
        );
        assert!(p.capabilities().tool_use);
        let tools = agent_specs();
        let mut stream = open(&p, &[user("CALL")], &tools).await;
        assert_eq!(next_text(&mut stream).await, "before");
        let (name, n, reply) = next_call(&mut stream).await;
        assert_eq!((name.as_str(), n), ("send_to", 70));
        reply.send(result("届いた \"ok\"\n2")).unwrap();
        assert_answered(&within(drain(&mut stream)).await, "after");
        drop(stream);
        let mut stream = open(&p, &[user("CALL"), user("b")], &tools).await;
        assert_answered(&within(drain(&mut stream)).await, "ok2");

        assert_eq!(
            answers(dir.path()),
            [(70, codex_result("届いた \"ok\"\n2", false))]
        );
        let init = &received_of(dir.path(), "initialize")[0]["params"];
        assert_eq!(init["capabilities"]["experimentalApi"], true);
        let start = received_of(dir.path(), "thread/start");
        assert_eq!(start.len(), 1);
        let offered = &start[0]["params"]["dynamicTools"][0];
        assert_eq!(offered["name"], "agent_cli");
        let names: Vec<&Value> = offered["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| &t["name"])
            .collect();
        assert_eq!(names, ["list_agents", "send_to", "stop_agent"]);
        let resume = &received_of(dir.path(), "thread/resume")[0]["params"];
        assert!(resume.get("dynamicTools").is_none(), "{resume}");
        assert_eq!(prompts(dir.path())[1], "b");
    }

    /// While a call waits, text, a further call and another request pass it,
    /// and the calls are answered in the order their results come.
    #[tokio::test]
    async fn a_waiting_call_holds_nothing_up() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*)
      started; call 70 1 send_to; text 1 on; call 71 1 list_agents
      say '{"id":72,"method":"item/tool/requestUserInput","params":{"threadId":"tid-j"}}' ;;
    *'"id":72,'*) text 1 asked ;;
    *'"id":71,'*) text 1 second ;;
    *'"id":70,'*) text 1 first; ended 1 completed ;;
"#,
        );
        let mut stream = open(&p, &[user("a")], &agent_specs()).await;
        let (_, first, reply1) = next_call(&mut stream).await;
        assert_eq!(next_text(&mut stream).await, "on");
        let (_, second, reply2) = next_call(&mut stream).await;
        assert_eq!((first, second), (70, 71));
        assert!(next_text(&mut stream).await.contains("refused"));
        assert_eq!(next_text(&mut stream).await, "asked");
        reply2.send(result("two")).unwrap();
        assert_eq!(next_text(&mut stream).await, "second");
        reply1.send(result("one")).unwrap();
        assert_answered(&within(drain(&mut stream)).await, "first");
        let ids: Vec<u64> = answers(dir.path()).iter().map(|a| a.0).collect();
        assert_eq!(ids, [72, 71, 70]);
    }

    /// A repeated request runs nothing, neither while the first one is open
    /// nor after its answer, and gets one of its own only then.
    #[tokio::test]
    async fn a_repeated_call_runs_once() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*) started; call 70 1 send_to; call 70 1 send_to; text 1 on ;;
    *'"id":70,'*'"success":true'*) call 70 1 send_to ;;
    *'"id":70,'*) text 1 refused; ended 1 completed ;;
"#,
        );
        let mut stream = open(&p, &[user("a")], &agent_specs()).await;
        let (_, _, reply) = next_call(&mut stream).await;
        assert_eq!(next_text(&mut stream).await, "on");
        reply.send(result("one")).unwrap();
        assert_answered(&within(drain(&mut stream)).await, "refused");
        assert_eq!(
            answers(dir.path()),
            [
                (70, codex_result("one", false)),
                (70, codex_result(REPEATED, true))
            ]
        );
    }

    /// The consumer may ignore the event; the turn goes on with an error.
    #[tokio::test]
    async fn a_call_nobody_takes_is_answered_with_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*) started; call 70 1 send_to ;;
    *'"id":70,'*) text 1 on; ended 1 completed ;;
"#,
        );
        let mut stream = open(&p, &[user("a")], &agent_specs()).await;
        drop(next_call(&mut stream).await);
        assert_answered(&within(drain(&mut stream)).await, "on");
        let answers = answers(dir.path());
        assert_eq!(answers, [(70, codex_result(NO_RESULT, true))]);
    }

    #[tokio::test]
    async fn a_call_of_another_turn_or_tool_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cases = r#"
    *'"method":"thread/start"'*)
      call 60 1 send_to
      say '{"id":'$id',"result":{"thread":{"id":"tid-j"}}}' ;;
    *'"method":"turn/start"'*)
      started; call 70 9 send_to; call 71 1 bash
      say '{"id":72,"method":"item/tool/call","params":{"threadId":"tid-j","turnId":"t1","namespace":"x","tool":"send_to","arguments":{}}}'
      say '{"id":73,"method":"item/tool/call","params":{"threadId":"sub","turnId":"t1","namespace":"agent_cli","tool":"send_to","arguments":{}}}' ;;
    *'"id":73,'*) text 1 on; ended 1 completed ;;
"#;
        let p = app_server(dir.path(), cases);
        let mut stream = open(&p, &[user("a")], &agent_specs()).await;
        let evs = within(drain(&mut stream)).await;
        assert!(errors_of(&evs).is_empty(), "{evs:?}");
        let text = super::tests::text_of(&evs);
        assert_eq!(text.matches("refused: codex asked for a tool").count(), 5);
        assert!(text.ends_with("\non"), "{text}");
        let answers = answers(dir.path());
        assert_eq!(answers.len(), 5);
        assert!(answers.iter().all(|(_, a)| failed(a)), "{answers:?}");
        assert_eq!(answers[2].0, 71);
        assert!(answers[2].1.to_string().contains("bash"), "{answers:?}");

        // Nothing offered: refused as ever.
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(dir.path(), cases);
        let evs = run_app_turn(&p, &[user("a")]).await;
        assert!(evs
            .iter()
            .all(|e| !matches!(e, ProviderEvent::HostedCall { .. })));
    }

    #[tokio::test]
    async fn the_time_limit_stands_still_while_a_call_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let bin = scenario(
            dir.path(),
            r#"
    *'"method":"turn/start"'*) started; call 70 $n send_to; call 71 $n send_to ;;
    *'"id":71,'*) [ $n -eq 1 ] && ended 1 completed ;;
"#,
        );
        let p = provider(bin, |s| {
            s.transport = Transport::AppServer;
            s.turn_timeout = Duration::from_secs(1);
        });
        let tools = agent_specs();
        let mut stream = open(&p, &[user("a")], &tools).await;
        let one = next_call(&mut stream).await.2;
        let two = next_call(&mut stream).await.2;
        let wait = |ms| tokio::time::sleep(Duration::from_millis(ms));
        tokio::select! {
            ev = stream.next() => panic!("{ev:?}"),
            _ = wait(1300) => {}
        }
        // One of the two is still open.
        one.send(result("1")).unwrap();
        tokio::select! {
            ev = stream.next() => panic!("{ev:?}"),
            _ = wait(1300) => {}
        }
        two.send(result("2")).unwrap();
        assert_answered(&within(drain(&mut stream)).await, "");
        drop(stream);

        // Afterwards the rest of the time runs, and no more than that.
        let mut stream = open(&p, &[user("a"), user("b")], &tools).await;
        let one = next_call(&mut stream).await.2;
        let two = next_call(&mut stream).await.2;
        tokio::select! {
            ev = stream.next() => panic!("{ev:?}"),
            _ = wait(1300) => {}
        }
        one.send(result("1")).unwrap();
        two.send(result("2")).unwrap();
        let since = Instant::now();
        let evs = within(drain(&mut stream)).await;
        assert!(errors_of(&evs)[0].contains("turn timed out"), "{evs:?}");
        assert!(since.elapsed() < Duration::from_millis(1500));
    }

    /// Cancelled with a call open, one unseen and one that comes while the
    /// turn is stopped: each is answered with an error.
    #[tokio::test]
    async fn a_cancelled_turn_answers_its_calls_and_the_next_one_is_clean() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*CALL*) started; call 70 $n send_to; call 71 $n send_to ;;
    *'"method":"turn/interrupt"'*)
      call 72 $n send_to; text $n late
      say '{"id":'$id',"result":{}}'; ended $n interrupted ;;
"#,
        );
        let tools = agent_specs();
        let mut stream = open(&p, &[user("CALL")], &tools).await;
        let reply = next_call(&mut stream).await.2;
        drop(stream);
        assert!(reply.is_closed());

        // Nothing of the first turn was recorded, so it is all sent again.
        let mut stream = open(&p, &[user("CALL"), user("b")], &tools).await;
        assert!(matches!(
            within(stream.next()).await,
            Some(ProviderEvent::HostedCall { .. })
        ));
        drop(stream);
        let mut stream = open(&p, &[user("c")], &tools).await;
        assert_answered(&within(drain(&mut stream)).await, "ok3");
        assert_eq!(spawns(dir.path()), 1);
        let answers = answers(dir.path());
        let mut ids: Vec<u64> = answers.iter().map(|a| a.0).collect();
        ids.sort();
        assert_eq!(ids, [70, 70, 71, 71, 72, 72]);
        assert!(answers.iter().all(|(_, a)| failed(a)), "{answers:?}");
        // The turn is stopped before the errors could make it go on.
        let first = received(dir.path())
            .into_iter()
            .position(|m| m.get("method").is_none());
        let stop = received(dir.path())
            .into_iter()
            .position(|m| m["method"] == "turn/interrupt");
        assert!(stop < first);
    }

    #[tokio::test]
    async fn the_end_of_the_turn_or_of_the_child_withdraws_open_calls() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*END*) started; call 70 $n send_to; ended $n completed ;;
    *'"method":"turn/start"'*DIE*) started; call 70 $n send_to; echo last words >&2; exit 3 ;;
"#,
        );
        let tools = agent_specs();
        let mut stream = open(&p, &[user("END")], &tools).await;
        let reply = next_call(&mut stream).await.2;
        assert_answered(&within(drain(&mut stream)).await, "");
        assert!(reply.is_closed());
        drop(stream);

        let history = [user("END"), user("DIE")];
        let mut stream = open(&p, &history, &tools).await;
        let reply = next_call(&mut stream).await.2;
        let evs = within(drain(&mut stream)).await;
        assert!(reply.is_closed());
        let errors = errors_of(&evs);
        assert!(errors[0].contains("link lost mid-turn"), "{errors:?}");
        assert!(errors[0].contains("last words"), "{errors:?}");
        drop(stream);

        let history = [user("END"), user("DIE"), user("b")];
        let mut stream = open(&p, &history, &tools).await;
        assert_answered(&within(drain(&mut stream)).await, "ok1");
        let answers = answers(dir.path());
        assert_eq!(answers, [(70, codex_result(TURN_OVER, true))]);
    }

    /// Codex says so when it no longer waits for a request.
    #[tokio::test]
    async fn a_call_codex_gives_up_is_withdrawn() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*)
      started; call 70 1 send_to
      say '{"method":"serverRequest/resolved","params":{"threadId":"tid-j","requestId":70}}'
      text 1 on; ended 1 completed ;;
"#,
        );
        let mut stream = open(&p, &[user("a")], &agent_specs()).await;
        let reply = next_call(&mut stream).await.2;
        assert_eq!(next_text(&mut stream).await, "on");
        assert!(reply.is_closed());
        assert_answered(&within(drain(&mut stream)).await, "");
        assert!(answers(dir.path()).is_empty());
    }

    /// The server writes more than the pipe holds and reads only then.
    #[tokio::test]
    async fn a_large_answer_and_a_busy_server_do_not_block_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"turn/start"'*)
      started; call 70 1 send_to; sleep 0.3
      pad=$(head -c 2000 /dev/zero | tr '\0' x); i=0
      while [ $i -lt 200 ]; do text 1 $pad; i=$((i+1)); done ;;
    *'"id":70,'*) ended 1 completed ;;
"#,
        );
        let mut stream = open(&p, &[user("a")], &agent_specs()).await;
        let reply = next_call(&mut stream).await.2;
        let large = "y".repeat(300_000);
        reply.send(result(&large)).unwrap();
        let evs = within(drain(&mut stream)).await;
        assert!(errors_of(&evs).is_empty(), "{evs:?}");
        assert_eq!(super::tests::text_of(&evs).len(), 400_000);
        assert!(answers(dir.path()) == [(70, codex_result(&large, false))]);
    }

    /// The list belongs to the thread: another one needs another thread,
    /// a new child does not.
    #[tokio::test]
    async fn a_changed_offer_starts_a_new_thread_and_a_new_child_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(dir.path(), "");
        let history = [user("a"), user("b"), user("c"), user("d")];
        let turn = |n: usize, tools: Vec<ToolSpec>| {
            let (p, history) = (&p, &history[..n]);
            async move {
                let mut stream = open(p, history, &tools).await;
                let evs = within(drain(&mut stream)).await;
                assert!(errors_of(&evs).is_empty(), "{evs:?}");
            }
        };
        turn(1, agent_specs()).await;
        if let Some(server) = p.server.lock().await.as_mut() {
            server.child.kill().await.unwrap();
        }
        // A tool that is not offered makes no difference.
        turn(2, specs(&["send_to", "stop_agent", "list_agents", "read"])).await;
        assert_eq!(spawns(dir.path()), 2);
        assert_eq!(received_of(dir.path(), "thread/start").len(), 1);
        turn(3, specs(&["send_to"])).await;
        turn(4, specs(&["send_to"])).await;
        let starts = received_of(dir.path(), "thread/start");
        assert_eq!(starts.len(), 2);
        let offered = &starts[1]["params"]["dynamicTools"][0]["tools"];
        assert_eq!(offered.as_array().unwrap().len(), 1);
        assert_eq!(
            prompts(dir.path()),
            ["User: a", "b", "User: a\n\nUser: b\n\nUser: c", "d"]
        );
        assert_eq!(spawns(dir.path()), 2);
    }

    /// The request that condenses the history has no tools and a system
    /// text of its own. The conversation goes on whole, with its tools.
    #[tokio::test]
    async fn a_compaction_offers_nothing_and_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let p = provider(scenario(dir.path(), ""), |s| {
            s.transport = Transport::AppServer;
            s.agent_tools = args(&["bash", "nonsense"]);
        });
        let system = |text: &str| Message::System {
            content: text.into(),
        };
        let tools = agent_specs();
        let summarize = [system("condense"), user("old")];
        // As the first request, it starts a child that cannot take tools.
        for (history, tools) in [
            (&summarize[..], &[][..]),
            (&[system("p"), user("a")], &tools),
            (&[system("p"), user("a"), user("b")], &tools),
            (&summarize, &[]),
            (&[system("p"), system("sum"), user("c")], &tools),
            (&[system("p"), system("sum"), user("c"), user("d")], &tools),
        ] {
            let mut stream = open(&p, history, tools).await;
            let evs = within(drain(&mut stream)).await;
            assert!(errors_of(&evs).is_empty(), "{evs:?}");
        }
        assert_eq!(
            prompts(dir.path()),
            [
                "condense\n\nUser: old",
                "p\n\nUser: a",
                "b",
                "condense\n\nUser: old",
                "p\nsum\n\nUser: c",
                "d"
            ]
        );
        let offered: Vec<bool> = received_of(dir.path(), "thread/start")
            .iter()
            .map(|m| m["params"].get("dynamicTools").is_some())
            .collect();
        assert_eq!(offered, [false, true, false, true]);
        assert_eq!(spawns(dir.path()), 2);
        // The unknown name and the sandbox, each once in all these turns.
        assert_eq!(p.told.lock().unwrap().len(), 2);
    }

    /// At the start the user is told what is certain by then.
    #[test]
    fn the_start_tells_about_agent_tools() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(dir.path(), "");
        let told = |tools: &str, more: &str| {
            let cfg: Config = toml::from_str(&format!(
                "[provider]\nkind = \"codex-cli\"\n[provider.codex-cli]\nbin = {bin:?}\n{tools}\n{more}"
            ))
            .unwrap();
            let source = ConfigSource::default();
            let p = CodexCodeProvider::from_config(&cfg, &source).unwrap();
            let mut told: Vec<String> = p.told.lock().unwrap().iter().cloned().collect();
            told.sort();
            // The first request does not repeat it.
            p.offer(&crate::tools::ToolRegistry::build(&cfg, None, None).specs());
            let after = p.told.lock().unwrap().len();
            (told, after)
        };
        let (first, after) = told("agent_tools = [\"bash\", \"nonsense\"]", "");
        assert_eq!((first.len(), after), (2, 2), "{first:?}");
        assert!(first[0].contains("\"nonsense\"") && first[1] == "sandbox");
        for quiet in ["", "agent_tools = []", "agent_tools = [\"send_to\"]"] {
            assert_eq!(told(quiet, ""), (Vec::new(), 0));
        }
        let (first, _) = told("agent_tools = [\"mcp\"]", "");
        assert!(first[0].contains("[mcp] servers"), "{first:?}");
        // What the persona takes away neither runs nor gets a notice.
        let mut cfg: Config = toml::from_str(&format!(
            "[provider]\nkind = \"codex-cli\"\n[provider.codex-cli]\nbin = {bin:?}\n\
             agent_tools = [\"all\"]"
        ))
        .unwrap();
        cfg.start.allowed_tools = Some(vec!["send_to".into(), "read".into()]);
        cfg.start.denied_tools = Some(vec!["read".into()]);
        let p = CodexCodeProvider::from_config(&cfg, &ConfigSource::default()).unwrap();
        assert!(p.told.lock().unwrap().is_empty());
        // With servers, only the first request can tell.
        let server = "[[mcp.servers]]\nname = \"x\"\ncommand = \"x\"";
        let (first, after) = told("agent_tools = [\"mcp\"]", server);
        assert_eq!((first.len(), after), (0, 1));
    }

    /// Neither the requests nor the banner speak of tools of agent-cli where
    /// nobody is asked and none are written.
    #[test]
    fn the_default_tools_need_a_person_at_the_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub_bin(dir.path(), "");
        for (at_prompt, tools, offered) in [
            (true, "", 3),
            (false, "", 0),
            (true, "agent_tools = []", 0),
            (false, "agent_tools = [\"bash\"]", 1),
        ] {
            let mut cfg: Config = toml::from_str(&format!(
                "[provider]\nkind = \"codex-cli\"\n[provider.codex-cli]\nbin = {bin:?}\n{tools}"
            ))
            .unwrap();
            cfg.start.at_prompt = at_prompt;
            let p = CodexCodeProvider::from_config(&cfg, &ConfigSource::default()).unwrap();
            assert_eq!(p.offer(&agent_specs()).names().count(), offered);
            assert_eq!(p.capabilities().tool_use, offered > 0);
        }
    }

    #[tokio::test]
    async fn an_empty_agent_tools_sends_what_was_sent_without_the_feature() {
        let requests = |agent_tools: Option<Vec<String>>, tools: Vec<ToolSpec>| async move {
            let dir = tempfile::tempdir().unwrap();
            let p = provider(scenario(dir.path(), ""), |s| {
                s.transport = Transport::AppServer;
                s.agent_tools = agent_tools;
            });
            for history in [&[user("a")][..], &[user("a"), user("b")]] {
                let mut stream = open(&p, history, &tools).await;
                let evs = within(drain(&mut stream)).await;
                assert!(errors_of(&evs).is_empty(), "{evs:?}");
            }
            received(dir.path())
        };
        let off = requests(Some(Vec::new()), agent_specs()).await;
        assert_eq!(off, requests(None, Vec::new()).await);
        assert!(off[0]["params"].get("capabilities").is_none());
        assert!(off[2]["params"].get("dynamicTools").is_none());
    }

    #[tokio::test]
    async fn a_refused_offer_names_the_way_back() {
        let dir = tempfile::tempdir().unwrap();
        let p = app_server(
            dir.path(),
            r#"
    *'"method":"thread/start"'*)
      say '{"id":'$id',"error":{"code":-32600,"message":"dynamic tool name is reserved: x"}}' ;;
"#,
        );
        let mut stream = open(&p, &[user("a")], &agent_specs()).await;
        let errors = errors_of(&within(drain(&mut stream)).await);
        assert!(errors[0].contains("name is reserved"), "{errors:?}");
        assert!(errors[0].contains("agent_tools = []"), "{errors:?}");
        drop(stream);
        // Without an offer it is not the reason.
        let errors = errors_of(&run_app_turn(&p, &[user("a")]).await);
        assert!(!errors[0].contains("agent_tools"), "{errors:?}");
    }
}
