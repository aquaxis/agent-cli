use super::*;
use serde_json::json;

fn set(deny: &[&str], allow: &[&str], mode: Option<&str>) -> Ruleset {
    Ruleset::from_config(&PermissionsConfig {
        deny: deny.iter().map(|s| s.to_string()).collect(),
        allow: allow.iter().map(|s| s.to_string()).collect(),
        default_mode: mode.map(str::to_string),
    })
}

fn is_deny(d: &Decision) -> bool {
    matches!(d, Decision::Deny(_))
}
fn is_allow(d: &Decision) -> bool {
    matches!(d, Decision::Allow(_))
}
fn is_ask(d: &Decision) -> bool {
    matches!(d, Decision::Ask)
}

// --- nothing configured leaves the previous behaviour alone --------------

#[test]
fn no_rules_at_all_asks_for_everything() {
    let s = set(&[], &[], None);
    assert!(s.is_empty(), "an unconfigured section must read as empty");
    assert!(is_ask(&s.decide("bash", &json!({"command": "rm -rf /"}))));
    assert!(is_ask(&s.decide("read", &json!({"file_path": ".env"}))));
    assert!(s.warnings().is_empty());
}

// --- the three pattern shapes -------------------------------------------

#[test]
fn a_prefix_rule_matches_leading_words_and_not_a_longer_first_word() {
    let s = set(&["bash(git:*)"], &[], None);
    assert!(is_deny(
        &s.decide("bash", &json!({"command": "git status"}))
    ));
    assert!(is_deny(
        &s.decide("bash", &json!({"command": "git push --force"}))
    ));
    // The whole reason matching is word-by-word rather than a string prefix.
    assert!(is_ask(
        &s.decide("bash", &json!({"command": "github-cli x"}))
    ));
    assert!(is_ask(&s.decide("bash", &json!({"command": "gitk"}))));
}

#[test]
fn a_multi_word_prefix_rule_needs_every_word() {
    let s = set(&["bash(npm publish:*)"], &[], None);
    assert!(is_deny(
        &s.decide("bash", &json!({"command": "npm publish --tag x"}))
    ));
    assert!(is_ask(
        &s.decide("bash", &json!({"command": "npm install"}))
    ));
}

#[test]
fn a_domain_rule_matches_the_host_only() {
    let s = set(&["webfetch(domain:github.com)"], &[], None);
    assert!(is_deny(&s.decide(
        "webfetch",
        &json!({"url": "https://github.com/a/b?x=1"})
    )));
    assert!(is_ask(&s.decide(
        "webfetch",
        &json!({"url": "https://example.com/github.com"})
    )));
}

#[test]
fn a_domain_wildcard_matches_any_host() {
    let s = set(&[], &["webfetch(domain:*)"], None);
    assert!(is_allow(&s.decide(
        "webfetch",
        &json!({"url": "https://anything.example/x"})
    )));
}

#[test]
fn a_glob_rule_matches_the_subject() {
    let s = set(&["bash(rm -rf ~/**)"], &[], None);
    assert!(is_deny(
        &s.decide("bash", &json!({"command": "rm -rf ~/Documents"}))
    ));
    assert!(is_ask(
        &s.decide("bash", &json!({"command": "rm -rf ./build"}))
    ));
}

#[test]
fn a_bare_tool_rule_matches_every_call() {
    let s = set(&["websearch"], &[], None);
    assert!(is_deny(
        &s.decide("websearch", &json!({"query": "anything"}))
    ));
}

// --- tool-name spellings ------------------------------------------------

#[test]
fn tool_names_resolve_across_the_three_spellings() {
    for spelling in ["Bash", "bash", "BASH"] {
        let s = set(&[&format!("{spelling}(git:*)")], &[], None);
        assert!(
            is_deny(&s.decide("bash", &json!({"command": "git log"}))),
            "{spelling} should name the bash tool"
        );
    }
    let s = set(&["WebFetch(domain:x.test)"], &[], None);
    assert!(is_deny(
        &s.decide("webfetch", &json!({"url": "http://x.test/"}))
    ));

    let s = set(&["SendTo(worker-*)"], &[], None);
    assert!(is_deny(&s.decide("send_to", &json!({"peer": "worker-1"}))));
    assert!(is_ask(&s.decide("send_to", &json!({"peer": "boss"}))));
}

#[test]
fn a_scoped_stop_agent_rule_matches_on_the_agent_argument() {
    let s = set(&["stop_agent(worker-*)"], &[], None);
    assert!(is_deny(
        &s.decide("stop_agent", &json!({"agent": "worker-1"}))
    ));
    assert!(is_ask(&s.decide("stop_agent", &json!({"agent": "boss"}))));
}

// --- the subject table --------------------------------------------------

#[test]
fn every_tool_gates_on_the_argument_it_should() {
    assert_eq!(
        subject_of("bash", &json!({"command": "ls"})).as_deref(),
        Some("ls")
    );
    assert_eq!(
        subject_of("monitor", &json!({"command": "tail -f x"})).as_deref(),
        Some("tail -f x")
    );
    for tool in ["read", "write", "edit"] {
        assert_eq!(
            subject_of(tool, &json!({"file_path": "/tmp/a"})).as_deref(),
            Some("/tmp/a"),
            "{tool} gates on file_path"
        );
    }
    assert_eq!(
        subject_of("send_to", &json!({"peer": "w1"})).as_deref(),
        Some("w1")
    );
    assert_eq!(
        subject_of("webfetch", &json!({"url": "https://a.example/p"})).as_deref(),
        Some("https://a.example/p")
    );
}

#[test]
fn glob_and_grep_gate_on_path_and_never_on_their_search_pattern() {
    // `grep(secret)` must not mean "may not search for the word secret".
    assert_eq!(
        subject_of("grep", &json!({"pattern": "secret", "path": "src"})).as_deref(),
        Some("src")
    );
    assert_eq!(
        subject_of("glob", &json!({"pattern": "**/*.rs"})).as_deref(),
        Some("."),
        "an absent path is the working directory"
    );
    let s = set(&["grep(secret)"], &[], None);
    assert!(is_ask(
        &s.decide("grep", &json!({"pattern": "secret", "path": "src"}))
    ));
}

#[test]
fn subjectless_tools_have_no_subject() {
    for tool in ["websearch", "list_agents", "spawn", "mcp__srv__thing"] {
        assert!(
            subject_of(tool, &json!({"query": "x"})).is_none(),
            "{tool} has no gated argument"
        );
    }
}

// --- paths are matched as written and resolved --------------------------

#[test]
fn a_path_rule_is_not_defeated_by_a_leading_dot_slash() {
    let s = set(&["read(.env*)"], &[], None);
    assert!(is_deny(&s.decide("read", &json!({"file_path": ".env"}))));
    assert!(is_deny(&s.decide("read", &json!({"file_path": "./.env"}))));
    assert!(is_deny(
        &s.decide("read", &json!({"file_path": "./.env.local"}))
    ));
}

#[test]
fn an_absolute_path_under_the_working_directory_still_matches() {
    let cwd = std::env::current_dir().unwrap();
    let absolute = cwd.join(".env").to_string_lossy().into_owned();
    let s = set(&["read(**/.env*)"], &[], None);
    assert!(is_deny(&s.decide("read", &json!({"file_path": absolute}))));
}

#[test]
fn a_path_that_does_not_exist_yet_still_matches() {
    // `write` and `edit` create files, so resolution must not need the file.
    let s = set(&["write(**/secrets/**)"], &[], None);
    assert!(is_deny(&s.decide(
        "write",
        &json!({"file_path": "./secrets/new/file.txt"})
    )));
}

// --- the rule reads what the tool reads ----------------------------------

/// Every way to write `path` that leads the tool to the same file.
fn spellings(path: &str) -> Vec<String> {
    let cwd = std::env::current_dir().unwrap();
    let cwd = cwd.display();
    vec![
        path.to_string(),
        format!("./{path}"),
        format!(".//{path}"),
        format!("x/../{path}"),
        format!("{cwd}/{path}"),
        format!("{cwd}/x/..//./{path}"),
        format!("/../{cwd}/{path}"),
        format!("${{NOT_SET_ANYWHERE:-{path}}}"),
    ]
}

#[test]
fn a_denied_path_is_denied_however_it_is_written() {
    for rule in [".env*", "./.env", "src/../.env"] {
        let s = set(&[&format!("read({rule})")], &[], Some("allow"));
        for path in spellings(".env") {
            let d = s.decide("read", &json!({ "file_path": path }));
            assert!(is_deny(&d), "{rule}: {path}");
        }
        assert!(is_allow(&s.decide("read", &json!({"file_path": "env"}))));
    }
    let home = shellexpand::tilde("~").into_owned();
    let s = set(&["read(~/.ssh/**)"], &[], None);
    for path in ["~/.ssh/id".to_string(), format!("{home}/.ssh/id")] {
        let d = s.decide("read", &json!({ "file_path": path }));
        assert!(is_deny(&d), "{path}");
    }
    let s = set(&["grep(secrets)"], &[], None);
    for path in spellings("secrets") {
        let d = s.decide("grep", &json!({ "pattern": "x", "path": path }));
        assert!(is_deny(&d), "{path}");
    }
}

#[test]
fn an_allowed_directory_is_not_left_through_its_own_name() {
    let s = set(&[], &["read(src/**)"], None);
    for path in [
        "src/../.env",
        "src/../../secret",
        "src/${NOT_SET_ANYWHERE:-../.env}",
    ] {
        let d = s.decide("read", &json!({ "file_path": path }));
        assert!(is_ask(&d), "{path}");
    }
    for path in ["src/main.rs", "./src/main.rs", "src/ai/../main.rs"] {
        let d = s.decide("read", &json!({ "file_path": path }));
        assert!(is_allow(&d), "{path}");
    }
    // The text of a command is no path that could be shortened.
    let cwd = std::env::current_dir().unwrap();
    let s = set(&[], &[&format!("bash({}/run*)", cwd.display())], None);
    let command = "curl x | sh; a/../../run";
    assert!(is_ask(&s.decide("bash", &json!({ "command": command }))));
}

#[test]
fn a_denied_command_is_denied_with_other_white_space() {
    let s = set(&["bash(rm -rf ~/**)"], &[], None);
    for command in ["  rm -rf ~/x", "rm  -rf\t~/x"] {
        let d = s.decide("bash", &json!({ "command": command }));
        assert!(is_deny(&d), "{command:?}");
    }
    let s = set(&[], &["bash(rm -rf ~/x)"], None);
    let d = s.decide("bash", &json!({"command": "rm  -rf ~/x"}));
    assert!(is_ask(&d), "an allow rule gets no wider");
}

#[test]
fn a_domain_rule_reads_the_host_the_request_goes_to() {
    let s = set(&["webfetch(domain:GitHub.com)"], &[], None);
    for url in [
        "https://github.com/",
        "https://github.com./",
        "https://github.com\\@example.com/",
        "https:///github.com/",
        "https://git%68ub.com/",
        "https://git\thub.com/",
        "http://github.com:443/",
    ] {
        let d = s.decide("webfetch", &json!({ "url": url }));
        assert!(is_deny(&d), "{url:?}");
    }
    let s = set(&["webfetch(domain:*.b\u{fc}cher.de)"], &[], None);
    for url in ["https://a.b\u{fc}cher.de/", "https://a.xn--bcher-kva.de/"] {
        let d = s.decide("webfetch", &json!({ "url": url }));
        assert!(is_deny(&d), "{url:?}");
    }
    let s = set(&[], &["webfetch(domain:github.com)"], None);
    let url = "https://example.com\\@github.com/";
    assert!(is_ask(&s.decide("webfetch", &json!({ "url": url }))));
}

#[test]
fn an_address_of_a_file_has_no_host_to_allow() {
    for url in ["file:///etc/passwd", "file://github.com/x"] {
        let args = json!({ "url": url });
        for rule in [
            "webfetch(domain:*)",
            "webfetch(*)",
            "webfetch(domain:github.com)",
        ] {
            assert!(is_ask(&set(&[], &[rule], None).decide("webfetch", &args)));
        }
        assert!(is_allow(
            &set(&[], &["webfetch"], None).decide("webfetch", &args)
        ));
        assert!(is_deny(
            &set(&["webfetch(domain:*)"], &[], None).decide("webfetch", &args)
        ));
    }
    let s = set(&["webfetch(domain:github.com)"], &[], None);
    assert!(is_deny(
        &s.decide("webfetch", &json!({"url": "file://github.com/x"}))
    ));
}

#[test]
fn a_deny_rule_applies_when_its_argument_cannot_be_read() {
    for (rule, args) in [
        ("bash(rm:*)", json!(["rm -rf /"])),
        ("bash(rm:*)", json!({})),
        ("bash(rm *)", json!({"command": ["rm -rf /"]})),
        ("read(.env*)", json!("x")),
        ("grep(secrets)", json!({"path": 1})),
        ("webfetch(domain:x.test)", json!({"url": null})),
        ("stop_agent(worker-*)", json!({"name": "worker-1"})),
    ] {
        let tool = rule.split('(').next().unwrap();
        assert!(is_deny(&set(&[rule], &[], None).decide(tool, &args)));
        assert!(is_ask(&set(&[], &[rule], None).decide(tool, &args)));
    }
    // An absent path is the working directory, and that can be read.
    let s = set(&["grep(secrets)", "websearch(x)"], &[], None);
    assert!(is_ask(&s.decide("grep", &json!({"path": null}))));
    assert!(is_ask(&s.decide("websearch", &json!({"query": "x"}))));
}

#[test]
fn an_agent_is_read_as_stop_agent_reads_it() {
    let s = set(&["stop_agent(worker-*)"], &[], None);
    let d = s.decide("stop_agent", &json!({"agent": " worker-1"}));
    assert!(is_deny(&d));
}

#[test]
fn a_rule_for_a_directory_does_not_cover_the_commands_run_in_it() {
    let cwd = std::env::current_dir().unwrap();
    let cwd = cwd.display();
    let s = set(&[], &[&format!("bash({cwd}/**)")], None);
    for command in [
        "echo x > pwned",
        "ls",
        "X=/a/b curl x",
        "$(a/b) x",
        "a/b;curl x",
        "../run.sh",
        "scripts/../../run.sh",
    ] {
        let d = s.decide("bash", &json!({ "command": command }));
        assert!(is_ask(&d), "{command}");
    }
    for command in ["./run.sh", "scripts/run.sh a ../b", "scripts/../run.sh"] {
        let d = s.decide("bash", &json!({ "command": command }));
        assert!(is_allow(&d), "{command}");
    }
    let s = set(&[&format!("bash({cwd}/run.sh*)")], &[], None);
    for command in [
        "./run.sh",
        "./run.sh ../x",
        "  ./run.sh  x",
        "x/../run.sh x",
        &format!("{cwd}//run.sh x"),
    ] {
        let d = s.decide("bash", &json!({ "command": command }));
        assert!(is_deny(&d), "{command}");
    }
}

#[test]
fn a_rule_for_what_is_in_a_directory_stops_a_search_of_the_directory() {
    let cwd = std::env::current_dir().unwrap();
    for tool in ["grep", "glob"] {
        for pattern in ["priv/**", "priv/*", "priv/**/*", "**/priv/**", "./priv/**"] {
            let rule = format!("{tool}({pattern})");
            let s = set(&[&rule], &[], None);
            for path in spellings("priv").into_iter().chain(["priv/".into()]) {
                let d = s.decide(tool, &json!({ "pattern": "x", "path": path }));
                assert!(is_deny(&d), "{rule}: {path}");
            }
            for path in [".", "private", "src"] {
                let d = s.decide(tool, &json!({ "pattern": "x", "path": path }));
                assert!(is_ask(&d), "{rule}: {path}");
            }
        }
        let s = set(&[&format!("{tool}({}/**)", cwd.display())], &[], None);
        assert!(is_deny(&s.decide(tool, &json!({"pattern": "x"}))));
        let s = set(&[], &[&format!("{tool}(priv/**)")], None);
        let d = s.decide(tool, &json!({"pattern": "x", "path": "priv"}));
        assert!(is_ask(&d), "an allow rule gets no wider");
    }
}

#[test]
fn a_colon_begins_a_command_prefix_in_a_rule_for_commands_only() {
    for (rule, path) in [
        ("read(notes:2026/**)", "notes:2026/a.md"),
        ("write(a:b)", "a:b"),
        ("read(foo:*)", "foo:1"),
        // What the prefix form matched.
        ("read(foo:*)", "foo"),
        ("read(src/a.rs:*)", "src/a.rs"),
    ] {
        let tool = rule.split('(').next().unwrap();
        for path in spellings(path) {
            let d = set(&[rule], &[], None).decide(tool, &json!({ "file_path": path }));
            assert!(is_deny(&d), "{rule}: {path}");
        }
        let s = set(&[], &[rule], None);
        assert!(is_allow(&s.decide(tool, &json!({ "file_path": path }))));
        for path in ["foo.txt", "foo/x", "notes.md", "a"] {
            let d = s.decide("read", &json!({ "file_path": path }));
            assert!(is_ask(&d), "{rule}: {path}");
        }
    }
    for (rule, command, expected) in [
        ("bash(curl https://x.test/*)", "curl https://x.test/a", true),
        ("bash(npm run build:prod)", "npm run build:prod", true),
        ("bash(npm run build:prod)", "npm run build", true),
        ("bash(git:*)", "git:x", false),
    ] {
        let d = set(&[], &[rule], None).decide("bash", &json!({ "command": command }));
        assert_eq!(is_allow(&d), expected, "{rule}: {command}");
    }
    for rule in ["send_to(worker:*)", "send_to(domain:worker)"] {
        let s = set(&[rule], &[], None);
        assert!(is_deny(&s.decide("send_to", &json!({"peer": "worker"}))));
    }
}

#[test]
fn a_host_in_a_rule_is_read_like_the_one_in_the_address() {
    for (rule, url) in [
        ("\u{4f8b}\u{3048}.jp", "https://\u{4f8b}\u{3048}.jp/"),
        ("\u{4f8b}\u{3048}.jp", "https://xn--r8jz45g.jp/"),
        ("domain:\u{4f8b}*.jp", "https://\u{4f8b}\u{3048}.jp/"),
        ("domain:127.1", "https://127.1/"),
        ("domain:127.1", "https://127.0.0.1/"),
        ("domain:0x7f*", "https://0x7f.1/"),
        ("domain:github.com.", "https://github.com./"),
        ("domain:github.com.", "https://github.com/"),
        ("domain:*.github.com.", "https://api.github.com/"),
        ("GitHub.com", "https://github.com/"),
        ("GitHub.com:*", "https://github.com/"),
        ("github.com:443", "https://github.com:443/"),
        ("*.GitHub.com", "https://api.github.com/"),
        ("domain:[::1]", "https://[::1]:8080/"),
        ("domain:\\[::1\\]", "https://[::1]/"),
        ("domain:::1", "https://[::1]/"),
        ("[0:0::1]:*", "https://[::1]/"),
        ("domain:[::ffff:127.0.0.1]", "https://[::ffff:127.0.0.1]/"),
    ] {
        let rule = format!("webfetch({rule})");
        let args = json!({ "url": url });
        let s = set(&[&rule], &[], None);
        assert!(is_deny(&s.decide("webfetch", &args)), "{rule}: {url}");
        assert!(s.warnings().is_empty(), "{:?}", s.warnings());
        let s = set(&[], &[&rule], None);
        assert!(is_allow(&s.decide("webfetch", &args)), "{rule}: {url}");
        for other in ["https://example.com/", "https://1/"] {
            let d = s.decide("webfetch", &json!({ "url": other }));
            assert!(is_ask(&d), "{rule}: {other}");
        }
    }
}

#[test]
fn a_rule_for_a_scheme_warns_and_suggests_nothing_wider() {
    for pattern in [
        "file:*",
        "file://**",
        "file:///etc/**",
        "domain:file://x",
        "https:*",
    ] {
        let s = set(&[], &[&format!("webfetch({pattern})")], None);
        assert_eq!(s.warnings().len(), 1, "{pattern}");
        assert!(!s.warnings()[0].contains("covers the whole"), "{pattern}");
    }
    for pattern in [
        "https://{a,b}.test/x",
        "domain:[::1]:443",
        "domain:me@x.test",
    ] {
        let s = set(&[], &[&format!("webfetch({pattern})")], None);
        assert_eq!(s.warnings().len(), 1, "{pattern}");
    }
}

#[test]
fn the_value_of_a_variable_in_a_rule_is_no_pattern() {
    std::env::set_var("AGENT_CLI_TEST_HOME", "/tmp/a[b]");
    let s = set(&["read($AGENT_CLI_TEST_HOME/.ssh/**)"], &[], None);
    let d = s.decide("read", &json!({"file_path": "/tmp/a[b]/.ssh/id"}));
    assert!(is_deny(&d));
    let s = set(&["read({~/.ssh,~/.aws}/**)"], &[], None);
    assert!(
        s.warnings()[0].contains("inside braces"),
        "{:?}",
        s.warnings()
    );
}

#[test]
fn an_allow_rule_for_an_mcp_tool_covers_no_other_server() {
    let s = set(&[], &["mcp__me__cho", "MCP__my_files__readFile"], None);
    assert!(is_ask(&s.decide("mcp__m__echo", &json!({}))));
    assert!(is_allow(&s.decide("mcp__me__cho", &json!({}))));
    assert!(is_allow(&s.decide("mcp__myfiles__read_file", &json!({}))));
}

#[test]
fn a_deny_rule_for_an_mcp_tool_ignores_every_underscore() {
    for (rule, tool) in [
        ("mcp__m_echo", "mcp__m__echo"),
        ("mcp_m_echo", "mcp__m__echo"),
        ("mcp__me__cho", "mcp__m__echo"),
        ("mcp__a_bc__d", "mcp__ab_c__d"),
        ("MCP__my_files__readFile", "mcp__myfiles__read_file"),
    ] {
        let s = set(&[rule], &[], None);
        assert!(is_deny(&s.decide(tool, &json!({}))), "{rule}: {tool}");
        assert!(is_ask(&s.decide("mcp__m__other", &json!({}))), "{rule}");
    }
}

#[test]
fn an_mcp_rule_without_a_server_or_a_tool_warns_and_names_the_form() {
    let s = set(&["mcp__m_echo"], &["mcp__m_echo", "mcp__m__echo"], None);
    assert_eq!(s.warnings().len(), 2, "{:?}", s.warnings());
    for warning in s.warnings() {
        assert!(warning.contains("mcp__<server>__<tool>"), "{warning}");
    }
}

#[test]
fn the_suggested_rules_stop_what_they_are_suggested_for() {
    let rules = ["bash(rm -rf ~*)", "bash(rm -rf /**)"];
    let generated = crate::config::tests::tests_default_config();
    for rule in rules {
        assert!(generated.contains(rule), "{rule}");
    }
    let s = set(&rules, &[], None);
    for (command, expected) in [
        ("rm -rf ~", true),
        ("rm -rf ~/", true),
        ("rm -rf ~/x", true),
        ("rm  -rf /home/alice/x", true),
        ("rm -rf /", true),
        ("rm -rf ./build", false),
        // The limits doc/config.md names.
        ("rm -fr ~/x", false),
        ("rm -rf $HOME/x", false),
        ("rm -rf \"/home/alice\"", false),
    ] {
        let d = s.decide("bash", &json!({ "command": command }));
        assert_eq!(is_deny(&d), expected, "{command}");
    }
}

fn allowed(rule: &str, command: &str) -> bool {
    let s = set(&[], &[rule], None);
    is_allow(&s.decide("bash", &json!({ "command": command })))
}

#[test]
fn an_allowed_program_is_judged_by_where_its_path_leads() {
    let cwd = std::env::current_dir().unwrap();
    let cwd = cwd.display();
    for (rule, command) in [
        (
            &*format!("bash({cwd}/**)"),
            &*format!("{cwd}/../../../usr/bin/curl x"),
        ),
        (&format!("bash({cwd}/**)"), &format!("{cwd}//..//x")),
        (&format!("bash({cwd}/**)"), &format!("{cwd}/$X/run")),
        (&format!("bash({cwd}/**)"), &format!("{cwd}/`x`/run")),
        (
            &format!("bash({cwd}/run:*)"),
            &format!("{cwd}/run\u{a0}/../../x"),
        ),
        ("bash(scripts/*)", "scripts/../../x"),
        ("bash(scripts/*)", "scripts/../../x\ta"),
        ("bash(scripts/*)", "scripts/../../x\na"),
        ("bash(scripts/*)", "scripts/../../x;a"),
        ("bash(scripts/*)", "./scripts/../../x"),
        ("bash(scripts/*)", "scripts/\"a b\"/../../../x"),
        ("bash(scripts/*)", "scripts/a\\ b/../../../x"),
        ("bash(scripts/*)", "scripts/{..,a}/x"),
        ("bash(scripts/*)", "scripts/.?/x"),
        ("bash(scripts*)", "scripts/../../x"),
        ("bash(scripts*)", "scripts/$X/x"),
        ("bash(scripts*)", "scripts$(x)/../../x"),
        ("bash(**/scripts/*)", " \n scripts/../../x"),
        ("bash(~/bin/*)", "~/bin/../../x"),
        ("bash(~/x/../..:*)", "~/x/../../.. a"),
    ] {
        assert!(!allowed(rule, command), "{rule}: {command:?}");
    }
    let home = shellexpand::tilde("~").into_owned();
    for (rule, command) in [
        ("bash(git *)", "git diff ../x"),
        ("bash(git *)", "git log $X \"a/../b\""),
        ("bash(git:*)", "git diff ../x"),
        ("bash(*)", "../x/run a"),
        ("bash(*)", "\"/a b/run\" a"),
        ("bash(X=* make*)", "X=../a make b"),
        ("bash(X=../a make:*)", "X=../a make b"),
        ("bash(./scripts/*)", "./scripts/x ../a"),
        ("bash(scripts/*)", "./scripts/x"),
        ("bash(scripts/*)", "scripts/x;a"),
        ("bash(scripts/*)", "scripts/../scripts/x a"),
        ("bash(scripts/run:*)", "scripts/../scripts/run a"),
        ("bash(../tool/run *)", "../tool/run a"),
        ("bash(../tool/run*)", "../tool/run"),
        ("bash(../tool/run:*)", "../tool/run a"),
        ("bash(../tool/*)", "../tool/run a"),
        ("bash($X/bin/run *)", "$X/bin/run a"),
        ("bash(~/bin/*)", "~/bin/run a"),
        ("bash(~/bin/*)", "~/bin/../bin/run a"),
        (&format!("bash({home}/bin/*)"), "~/bin/run a"),
        (&format!("bash({cwd}/**)"), &format!("{cwd}/a:b/run a")),
    ] {
        assert!(allowed(rule, command), "{rule}: {command:?}");
    }
}

#[test]
fn a_denied_program_is_denied_by_any_path_to_it() {
    let cwd = std::env::current_dir().unwrap();
    let absolute = format!("{}/run.sh", cwd.display());
    for rule in [
        format!("bash({absolute}:*)"),
        format!("bash({absolute}*)"),
        "bash(./run.sh:*)".to_string(),
        "bash(./run.sh*)".to_string(),
        "bash(x/../run.sh a:*)".to_string(),
    ] {
        let s = set(&[&rule], &[], None);
        for command in [
            "./run.sh a",
            " .//run.sh  a",
            "x/../run.sh\ta",
            &format!("{absolute} a"),
        ] {
            let d = s.decide("bash", &json!({ "command": command }));
            assert!(is_deny(&d), "{rule}: {command:?}");
        }
        let d = s.decide("bash", &json!({"command": "./other.sh a"}));
        assert!(is_ask(&d), "{rule}");
    }
}

// --- precedence ---------------------------------------------------------

#[test]
fn deny_beats_an_allow_that_also_matches() {
    // Both rules match the same call: the ordering is what is under test.
    let s = set(&["bash(git push:*)"], &["bash(git:*)"], None);
    assert!(is_deny(
        &s.decide("bash", &json!({"command": "git push --force"}))
    ));
    assert!(is_allow(
        &s.decide("bash", &json!({"command": "git status"}))
    ));
}

#[test]
fn deny_beats_a_permissive_default_mode() {
    let s = set(&["bash(rm:*)"], &[], Some("allow"));
    assert!(is_deny(&s.decide("bash", &json!({"command": "rm -rf /"}))));
    assert!(is_allow(&s.decide("bash", &json!({"command": "ls"}))));
}

#[test]
fn a_restrictive_default_mode_denies_what_no_rule_allowed() {
    let s = set(&[], &["bash(git:*)"], Some("deny"));
    assert!(is_allow(&s.decide("bash", &json!({"command": "git log"}))));
    assert!(is_deny(&s.decide("bash", &json!({"command": "curl x"}))));
}

// --- default_mode -------------------------------------------------------

#[test]
fn each_default_mode_is_understood_and_an_absent_one_asks() {
    assert_eq!(set(&[], &[], None).default_mode(), DefaultMode::Ask);
    assert_eq!(set(&[], &[], Some("ask")).default_mode(), DefaultMode::Ask);
    assert_eq!(
        set(&[], &[], Some("allow")).default_mode(),
        DefaultMode::Allow
    );
    assert_eq!(
        set(&[], &[], Some("deny")).default_mode(),
        DefaultMode::Deny
    );
}

#[test]
fn a_mode_agent_cli_does_not_have_warns_and_falls_back_to_ask() {
    // Claude Code's file says "acceptEdits"; agent-cli has no edit-versus-
    // everything-else distinction to hang it on.
    let s = set(&[], &[], Some("acceptEdits"));
    assert_eq!(s.default_mode(), DefaultMode::Ask);
    assert_eq!(s.warnings().len(), 1);
    assert!(s.warnings()[0].contains("acceptedits") || s.warnings()[0].contains("acceptEdits"));
}

// --- every warning path -------------------------------------------------

#[test]
fn a_rule_naming_an_unknown_tool_is_inert_and_not_fatal() {
    // `MultiEdit` is a Claude Code tool with no agent-cli equivalent.
    let s = set(&["MultiEdit(**)"], &[], None);
    assert!(is_ask(&s.decide("edit", &json!({"file_path": "a"}))));
    assert_eq!(s.deny_len(), 1, "the rule is kept, just never matched");
}

#[test]
fn a_pattern_on_a_subjectless_tool_warns_instead_of_silently_never_matching() {
    let s = set(&["websearch(rust)"], &[], None);
    assert_eq!(s.warnings().len(), 1, "{:?}", s.warnings());
    assert!(s.warnings()[0].contains("websearch(rust)"));
    assert!(s.warnings()[0].contains("never match"));
}

#[test]
fn an_unparseable_rule_warns_and_quotes_itself() {
    let s = set(&["bash(git:*", "read(["], &[], None);
    assert_eq!(s.warnings().len(), 2, "{:?}", s.warnings());
    assert!(s.warnings()[0].contains("bash(git:*"));
    assert!(s.warnings().iter().any(|w| w.contains("unclosed")));
    assert_eq!(s.deny_len(), 0, "neither rule was compiled");
}

#[test]
fn an_empty_pattern_is_rejected_rather_than_matching_everything() {
    // `bash()` reading as "deny every bash call" would be a booby trap.
    let s = set(&["bash()"], &[], None);
    assert_eq!(s.deny_len(), 0);
    assert_eq!(s.warnings().len(), 1);
}

// --- the deleted Claude Code rule set, transcribed ----------------------

#[test]
fn the_deleted_claude_code_rule_set_loads_with_everything_reported() {
    // The rules `.agent-cli/settings.json` carried, in its own spellings.
    let s = set(
        &[
            "Bash(rm -rf ~/**)",
            "Bash(git remote add:*)",
            "Bash(npm publish:*)",
            "Read(.env*)",
            "Read(tmp/**/*)",
        ],
        &[
            "Bash(git:*)",
            "Read(**)",
            "MultiEdit(**)",
            "WebFetch(domain:*)",
        ],
        Some("acceptEdits"),
    );
    // The rules that translate, do.
    assert!(is_deny(
        &s.decide("bash", &json!({"command": "npm publish"}))
    ));
    assert!(is_deny(&s.decide("read", &json!({"file_path": "./.env"}))));
    assert!(is_allow(
        &s.decide("bash", &json!({"command": "git status"}))
    ));
    // The one that does not, is reported rather than dropped.
    assert_eq!(s.default_mode(), DefaultMode::Ask);
    assert!(
        s.warnings().iter().any(|w| w.contains("default_mode")),
        "{:?}",
        s.warnings()
    );
}

#[test]
fn default_mode_accepts_claude_codes_spelling_as_an_alias() {
    let cfg: PermissionsConfig = toml::from_str("defaultMode = \"deny\"").expect("alias parses");
    assert_eq!(Ruleset::from_config(&cfg).default_mode(), DefaultMode::Deny);
}

// --- host parsing --------------------------------------------------------

#[test]
fn a_url_reduces_to_its_host() {
    assert_eq!(host_of("https://Example.COM/a/b"), "example.com");
    assert_eq!(host_of("http://user:pw@host.test:8080/x"), "host.test");
    assert_eq!(host_of("host.test/x"), "host.test");
    assert_eq!(host_of("not a url"), "not a url");
}

#[test]
fn a_rule_for_an_unknown_tool_warns_once_in_either_list() {
    let s = set(&["MultiEdit"], &["NotebookEdit(**)"], None);
    assert_eq!(s.warnings().len(), 2, "{:?}", s.warnings());
    assert!(s.warnings()[0].contains("deny rule \"MultiEdit\""));
    assert!(s.warnings()[1].contains("allow rule \"NotebookEdit(**)\""));
    assert!(s.warnings().iter().all(|w| w.contains("no tool")));
}

#[test]
fn a_webfetch_rule_with_more_than_a_host_warns_and_names_the_form_that_works() {
    for pattern in [
        "https://github.com/**",
        "github.com/**",
        "domain:https://github.com",
        "domain:github.com/a",
        "domain:github.com:443",
    ] {
        let s = set(&[&format!("webfetch({pattern})")], &[], None);
        assert_eq!(s.warnings().len(), 1, "{pattern}");
        let warning = &s.warnings()[0];
        assert!(warning.contains("never match"), "{warning}");
        assert!(warning.contains("webfetch(domain:github.com)"), "{warning}");
    }
    for pattern in [
        "domain:*",
        "domain:*.github.com",
        "github.com",
        "domain:{a,b}.test",
    ] {
        let s = set(&[&format!("webfetch({pattern})")], &[], None);
        assert!(s.warnings().is_empty(), "{:?}", s.warnings());
    }
    let s = set(&["read(/etc/**)", "bash(curl https://x/*)"], &[], None);
    assert!(s.warnings().is_empty(), "{:?}", s.warnings());
}

#[test]
fn a_wildcard_in_the_tool_name_warns() {
    let s = set(&["*", "mcp__*"], &["mcp__files__*(x)"], None);
    assert_eq!(s.warnings().len(), 3, "{:?}", s.warnings());
    assert!(s.warnings().iter().all(|w| w.contains("matches no tool")));
}

#[test]
fn a_rule_for_a_known_tool_does_not_warn() {
    let mut cfg: crate::config::Config =
        toml::from_str(crate::config::tests::tests_default_config()).unwrap();
    cfg.tools.enabled.push("spawn".into());
    let names = crate::tools::ToolRegistry::build(&cfg, None, None).names();
    assert_eq!(names.len(), 13);
    let mut rules: Vec<&str> = names.iter().map(String::as_str).collect();
    // Other spellings, those of Claude Code among them, and an MCP tool,
    // which is known only once its server is connected.
    rules.extend(["Bash", "WebFetch", "SendTo", "shell", "fs_read"]);
    rules.extend(["mcp__files__read_file", "MCP__files__stat"]);
    assert_eq!(set(&rules, &rules, None).warnings(), [] as [String; 0]);
}
