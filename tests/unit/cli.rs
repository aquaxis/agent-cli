use super::*;

#[test]
fn cli_leads_help_with_usage_link() {
    // The top-level `--help` opens with the usage.md link on GitHub (the
    // repository URL from Cargo.toml, pinned to the `main` branch).
    let expected = format!(
        "Usage reference: {}/blob/main/doc/usage.md",
        env!("CARGO_PKG_REPOSITORY")
    );
    let rendered = Cli::command().render_help().to_string();
    let first = rendered
        .lines()
        .next()
        .unwrap_or_else(|| panic!("empty help output"));
    assert_eq!(first, expected, "help must lead with the usage.md link");
    assert!(
        rendered.contains("Usage: agent-cli"),
        "the link must precede the usage line, not replace it"
    );
}

#[test]
fn cli_help_compiles_and_lists_known_subcommands() {
    let cmd = Cli::command();
    let names: Vec<String> = cmd
        .get_subcommands()
        .map(|sc| sc.get_name().to_string())
        .collect();
    for required in &[
        "run",
        "serve",
        "spawn",
        "stop",
        "list",
        "groups",
        "send",
        "providers",
        "doctor",
        "update",
        "setup",
        "config",
        "ask",
        "mcp",
    ] {
        assert!(
            names.iter().any(|n| n == required),
            "subcommand `{required}` missing (have: {names:?})"
        );
    }
}

/// The `--provider` help names the kinds the program knows and, since a
/// section of the configuration file can be one, what else the name may
/// be. Pinned so the clause added for those sections stays in.
#[test]
fn the_provider_help_names_the_configured_sections_too() {
    let rendered = Cli::command().render_help().to_string();
    assert!(
        rendered.contains("claude / claude-cli / codex / codex-cli / strata / maya / coralbricks / ollama / opencode / opencode-go / llama.cpp) or the name of a [provider.<name>] section with api"),
        "the help must name the kinds and the sections of one's own: {rendered}"
    );
    // The kinds themselves are untouched by the clause.
    assert!(rendered.contains("llama.cpp)"));
}

#[test]
fn cli_parses_run_with_persona_and_provider() {
    // Explicit run subcommand
    let cli = Cli::try_parse_from([
        "agent-cli",
        "--config",
        "/tmp/x.toml",
        "run",
        "--name",
        "alice",
        "--provider",
        "ollama",
        "--model",
        "glm-5.1:cloud",
        "--persona",
        "/tmp/p.md",
        "--auto-approve-tools",
    ])
    .expect("parse run args");
    assert_eq!(cli.config.len(), 1);
    assert!(matches!(cli.command, Some(Command::Run)));
    assert_eq!(cli.run_args.name.as_deref(), Some("alice"));
    assert_eq!(cli.run_args.provider.as_deref(), Some("ollama"));
    assert_eq!(cli.run_args.model.as_deref(), Some("glm-5.1:cloud"));
    assert!(cli.run_args.auto_approve_tools);

    // Subcommand omitted (equivalent to `run`)
    let cli = Cli::try_parse_from([
        "agent-cli",
        "--name",
        "alice",
        "--provider",
        "ollama",
        "--model",
        "glm-5.1:cloud",
        "--persona",
        "/tmp/p.md",
        "--auto-approve-tools",
    ])
    .expect("parse run args without subcommand");
    assert!(cli.command.is_none());
    assert_eq!(cli.run_args.name.as_deref(), Some("alice"));
    assert_eq!(cli.run_args.provider.as_deref(), Some("ollama"));
    assert_eq!(cli.run_args.model.as_deref(), Some("glm-5.1:cloud"));
    assert!(cli.run_args.persona.is_some());
    assert!(cli.run_args.auto_approve_tools);
}

#[test]
fn cli_parses_setup_aiprj() {
    let parse =
        |args: &[&str]| Cli::try_parse_from([&["agent-cli"], args].concat()).and_then(Cli::checked);
    let dir = |args: &[&str]| parse(args).expect("parse --setup-aiprj").setup_aiprj;
    assert_eq!(dir(&[]), None);
    assert_eq!(dir(&["--setup-aiprj"]), Some(".".into()));
    assert_eq!(dir(&["--setup-aiprj=a b"]), Some("a b".into()));
    assert_eq!(dir(&["--setup-aiprj=-x"]), Some("-x".into()));

    // The configuration is not read, and AGENT_CLI_CONFIG counts as this.
    assert!(parse(&["--config", "/tmp/x.toml", "--setup-aiprj"]).is_ok());

    for args in [
        &["--setup-aiprj="][..],
        &["--setup-aiprj", "some/dir"],
        &["--setup-aiprj", "list"],
        &["--setup-aiprj", "run"],
        &["--setup-aiprj", "setup"],
        &["--setup-aiprj=x", "one-shot", "hi"],
        &["run", "--setup-aiprj"],
        &["--setup-aiprj", "--provider", "ollama"],
        &["--auto-approve-tools", "--setup-aiprj=x"],
        &["--setup-aiprj", "--exit-when-idle"],
    ] {
        assert!(parse(args).is_err(), "{args:?} must be refused");
    }
}

#[test]
fn cli_parses_send_subcommand() {
    let cli =
        Cli::try_parse_from(["agent-cli", "send", "alice", "hello world"]).expect("parse send");
    match cli.command {
        Some(Command::Send { peer, text }) => {
            assert_eq!(peer, "alice");
            assert_eq!(text, "hello world");
        }
        other => panic!("expected Send, got {other:?}"),
    }
}

#[test]
fn cli_parses_setup() {
    let cli = Cli::try_parse_from(["agent-cli", "setup"]).expect("parse setup");
    assert!(matches!(cli.command, Some(Command::Setup)));
    assert!(Cli::try_parse_from(["agent-cli", "setup", "some/dir"]).is_err());
}

#[test]
fn cli_parses_config_subcommands() {
    for action in ["show", "edit", "path"] {
        let cli = Cli::try_parse_from(["agent-cli", "config", action])
            .unwrap_or_else(|e| panic!("parse config {action}: {e}"));
        match cli.command {
            Some(Command::Config { .. }) => {}
            other => panic!("expected Config, got {other:?}"),
        }
    }
}

#[test]
fn cli_parses_ask_subcommand() {
    let cli = Cli::try_parse_from(["agent-cli", "ask", "alice", "hello"]).expect("parse ask");
    match cli.command {
        Some(Command::Ask {
            peer,
            text,
            timeout,
        }) => {
            assert_eq!(peer, "alice");
            assert_eq!(text, "hello");
            assert_eq!(timeout, 120);
        }
        other => panic!("expected Ask, got {other:?}"),
    }
}

#[test]
fn cli_parses_spawn_with_run_args() {
    let cli = Cli::try_parse_from([
        "agent-cli",
        "spawn",
        "--name",
        "worker",
        "--provider",
        "ollama",
    ])
    .expect("parse spawn");
    assert!(matches!(cli.command, Some(Command::Spawn)));
    assert_eq!(cli.run_args.name.as_deref(), Some("worker"));
    assert_eq!(cli.run_args.provider.as_deref(), Some("ollama"));
}

#[test]
fn cli_parses_serve() {
    let cli = Cli::try_parse_from(["agent-cli", "serve", "--name", "worker"]).expect("parse serve");
    assert!(matches!(
        cli.command,
        Some(Command::Serve { sub_agent: false })
    ));
    assert_eq!(cli.run_args.name.as_deref(), Some("worker"));
}

#[test]
fn cli_parses_group_flag() {
    let cli = Cli::try_parse_from(["agent-cli", "spawn", "--group", "team", "--name", "w"])
        .expect("parse spawn --group");
    assert!(matches!(cli.command, Some(Command::Spawn)));
    assert_eq!(cli.run_args.group.as_deref(), Some("team"));

    let cli = Cli::try_parse_from(["agent-cli", "serve", "--group", "team"])
        .expect("parse serve --group");
    assert!(matches!(
        cli.command,
        Some(Command::Serve { sub_agent: false })
    ));
    assert_eq!(cli.run_args.group.as_deref(), Some("team"));
}

#[test]
fn cli_parses_list_group() {
    let cli =
        Cli::try_parse_from(["agent-cli", "list", "--group", "team"]).expect("parse list --group");
    match cli.command {
        Some(Command::List { group }) => assert_eq!(group.as_deref(), Some("team")),
        other => panic!("expected List, got {other:?}"),
    }

    // No filter → None
    let cli = Cli::try_parse_from(["agent-cli", "list"]).expect("parse list");
    match cli.command {
        Some(Command::List { group }) => assert!(group.is_none()),
        other => panic!("expected List, got {other:?}"),
    }
}

#[test]
fn cli_parses_groups() {
    let cli = Cli::try_parse_from(["agent-cli", "groups"]).expect("parse groups");
    assert!(matches!(cli.command, Some(Command::Groups)));
}

#[test]
fn cli_parses_update() {
    let cli = Cli::try_parse_from(["agent-cli", "update"]).expect("parse update");
    match cli.command {
        Some(Command::Update {
            check,
            force,
            yes,
            git_ref,
        }) => {
            assert!(!check && !force && !yes && git_ref.is_none());
        }
        other => panic!("expected Update, got {other:?}"),
    }

    let cli = Cli::try_parse_from([
        "agent-cli",
        "update",
        "--check",
        "--force",
        "--yes",
        "--ref",
        "v0.6.0",
    ])
    .expect("parse update with flags");
    match cli.command {
        Some(Command::Update {
            check,
            force,
            yes,
            git_ref,
        }) => {
            assert!(check && force && yes);
            assert_eq!(git_ref.as_deref(), Some("v0.6.0"));
        }
        other => panic!("expected Update, got {other:?}"),
    }
}

#[test]
fn cli_parses_mcp() {
    let cli = Cli::try_parse_from(["agent-cli", "mcp", "list"]).expect("parse mcp list");
    match cli.command {
        Some(Command::Mcp { action }) => {
            assert!(matches!(action, crate::cli::McpAction::List));
        }
        other => panic!("expected Mcp, got {other:?}"),
    }
}

#[test]
fn cli_parses_stop() {
    let cli = Cli::try_parse_from(["agent-cli", "stop", "worker"]).expect("parse stop");
    match cli.command {
        Some(Command::Stop { peer }) => assert_eq!(peer, "worker"),
        other => panic!("expected Stop, got {other:?}"),
    }
}

#[test]
fn cli_parses_ask_with_timeout() {
    let cli = Cli::try_parse_from(["agent-cli", "ask", "--timeout", "30", "alice", "hi"])
        .expect("parse ask with timeout");
    match cli.command {
        Some(Command::Ask {
            peer,
            text,
            timeout,
        }) => {
            assert_eq!(peer, "alice");
            assert_eq!(text, "hi");
            assert_eq!(timeout, 30);
        }
        other => panic!("expected Ask, got {other:?}"),
    }
}
