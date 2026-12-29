use super::*;

/// A `ToolCtx` for tool tests: a fresh agent id, no group or event channel,
/// no ancestors, and the default spawn bounds. Every tool's test module uses
/// this one context so a field added to `ToolCtx` is filled in one place.
pub(crate) fn test_ctx() -> ToolCtx {
    test_ctx_in(PathBuf::from("/tmp"))
}

/// The same test context, pointed at the registry directory a test's fixture
/// lives in. A tool that resolves peers (`send_to`) needs the directory; every
/// other field keeps the defaults `test_ctx` documents.
pub(crate) fn test_ctx_in(registry_dir: PathBuf) -> ToolCtx {
    ToolCtx {
        self_id: AgentId::new(),
        group: None,
        registry_dir,
        config_source: Default::default(),
        event_tx: None,
        ancestors: Vec::new(),
        spawn_limits: crate::swarm::SpawnLimits::default(),
        spawn_exit_when_idle: true,
    }
}

fn default_cfg() -> Config {
    toml::from_str(crate::config::tests::tests_default_config()).unwrap()
}

#[test]
fn default_registry_registers_renamed_and_new_tools() {
    let cfg = default_cfg();
    let reg = ToolRegistry::build(&cfg, None, None);
    // All implemented candidate tools are registered regardless of enabled
    // list (enabled filtering happens in build()).
    for name in [
        "bash",
        "read",
        "write",
        "send_to",
        "monitor",
        "edit",
        "glob",
        "grep",
        "websearch",
        "webfetch",
    ] {
        assert!(reg.get(name).is_some(), "tool not registered: {name}");
    }
}

#[test]
fn default_registry_omits_old_tool_names() {
    let cfg = default_cfg();
    let reg = ToolRegistry::build(&cfg, None, None);
    for old in ["shell", "fs_read", "fs_write"] {
        assert!(
            reg.get(old).is_none(),
            "old tool name still registered: {old}"
        );
    }
}

#[test]
fn legacy_enabled_names_activate_renamed_tools() {
    // An existing config file that still lists the pre-rename tool names
    // must keep the renamed tools available (backward compatibility).
    let toml_src = r#"
[provider]
kind = "claude"
[tools]
enabled = ["shell", "fs_read", "fs_write", "send_to"]
"#;
    let cfg: Config = toml::from_str(toml_src).unwrap();
    let reg = ToolRegistry::build(&cfg, None, None);
    assert!(
        reg.get("bash").is_some(),
        "legacy 'shell' should enable bash"
    );
    assert!(
        reg.get("read").is_some(),
        "legacy 'fs_read' should enable read"
    );
    assert!(
        reg.get("write").is_some(),
        "legacy 'fs_write' should enable write"
    );
    assert!(reg.get("send_to").is_some());
    // Legacy names themselves are not registered as tool keys.
    assert!(reg.get("shell").is_none());
    assert!(reg.get("fs_read").is_none());
}

#[test]
fn legacy_tools_shell_block_parses_as_bash() {
    // A legacy `[tools.shell]` block must still parse (into the bash config)
    // rather than breaking config loading.
    let toml_src = r#"
[provider]
kind = "claude"
[tools]
enabled = ["bash"]
[tools.shell]
timeout_secs  = 60
max_output_kb = 256
"#;
    let cfg: Config = toml::from_str(toml_src).unwrap();
    // `timeout_secs` has no equivalent and is ignored; `max_output_kb` is
    // honored; `timeout_ms` falls back to its default.
    assert_eq!(cfg.tools.bash.max_output_kb, 256);
    assert_eq!(cfg.tools.bash.timeout_ms, 120_000);
}

#[test]
fn default_registry_respects_enabled_filter() {
    let cfg = default_cfg();
    let reg = ToolRegistry::build(&cfg, None, None);
    // The default enabled list does NOT include the network tools.
    assert!(reg.get("bash").is_some());
    assert!(reg.get("websearch").is_some()); // registered (candidate), enabled-independent
                                             // With an explicit allowlist, only allowlisted tools remain.
    let allow = vec!["read".to_string(), "edit".to_string()];
    let reg2 = ToolRegistry::build(&cfg, Some(&allow), None);
    assert!(reg2.get("read").is_some());
    assert!(reg2.get("edit").is_some());
    assert!(
        reg2.get("bash").is_none(),
        "bash should be filtered out by allowlist"
    );
}

struct Named(&'static str);

#[async_trait]
impl Tool for Named {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        ""
    }
    fn schema(&self) -> Value {
        Value::Null
    }
    async fn invoke(&self, _: Value, _: &ToolCtx) -> Result<ToolOutput> {
        Ok(ToolOutput::ok(""))
    }
}

#[test]
fn the_tools_are_offered_in_the_configured_order() {
    let mut cfg = default_cfg();
    cfg.tools.enabled = ["webfetch", "shell", "grep", "bash", "read", "edit"]
        .map(String::from)
        .to_vec();
    let mut reg = ToolRegistry::build(&cfg, None, None);
    reg.attach(
        vec![Arc::new(Named("mcp__z__b")), Arc::new(Named("mcp__a__a"))],
        None,
        None,
    );
    let offered: Vec<String> = reg.specs().into_iter().map(|s| s.name).collect();
    let expected = [
        "webfetch",
        "bash",
        "grep",
        "read",
        "edit",
        "mcp__z__b",
        "mcp__a__a",
    ];
    assert_eq!(offered, expected);
}
