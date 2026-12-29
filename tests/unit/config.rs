use std::path::Path;

use super::layers::{canonicalize_aliases, local_path_in};
use super::load::{create_new, write_default_by, DEFAULT_CONFIG};
use super::*;
use crate::theme::ColorMode;

pub(crate) fn tests_default_config() -> &'static str {
    DEFAULT_CONFIG
}

/// The section of `kind` in example/config.example.toml with the settings of
/// `changes` laid over it, and `changes` alone. Where the example writes defaults
/// only, a backend has to treat both alike.
pub(crate) fn tests_example_entry(kind: &str, changes: &str) -> (ProviderEntry, ProviderEntry) {
    let example: toml::Value =
        toml::from_str(include_str!("../../example/config.example.toml")).unwrap();
    let changes: toml::Value = toml::from_str(changes).unwrap();
    let section = example["provider"][kind].clone();
    (
        merge(section, changes.clone()).try_into().unwrap(),
        changes.try_into().unwrap(),
    )
}

#[test]
fn ui_selection_keys_default_to_on_and_the_terminals_own_clipboard() {
    let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    assert!(cfg.ui.mouse_select, "selecting the log is on by default");
    assert_eq!(cfg.ui.copy_command, "", "OSC 52 unless a command is named");
    // Absent from an older config file: the defaults still apply.
    let bare: Config =
        toml::from_str("[provider]\nkind = \"claude\"\n\n[ui]\nmouse_scroll = true\n").unwrap();
    assert!(bare.ui.mouse_select);
    assert_eq!(bare.ui.copy_command, "");
}

#[test]
fn ui_selection_keys_parse() {
    let cfg: Config = toml::from_str(
        "[provider]\nkind = \"claude\"\n\n[ui]\nmouse_select = false\ncopy_command = \"wl-copy\"\n",
    )
    .unwrap();
    assert!(!cfg.ui.mouse_select);
    assert_eq!(cfg.ui.copy_command, "wl-copy");
}

#[test]
fn the_logo_theme_defaults_to_ocean_and_parses_every_theme() {
    let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    assert_eq!(cfg.ui.logo_theme, "ocean", "the default theme of the logo");
    let bare: Config = toml::from_str("[provider]\nkind = \"claude\"\n").unwrap();
    assert_eq!(
        bare.ui.logo_theme, "ocean",
        "absent from an older file: the default"
    );
    let ember: Config =
        toml::from_str("[provider]\nkind = \"claude\"\n\n[ui]\nlogo_theme = \"ember\"\n").unwrap();
    assert_eq!(ember.ui.logo_theme, "ember");
    // An unknown name is not refused by the parser; the logo shows the default.
    let odd: Config =
        toml::from_str("[provider]\nkind = \"claude\"\n\n[ui]\nlogo_theme = \"gold\"\n").unwrap();
    assert_eq!(odd.ui.logo_theme, "gold");
}

#[test]
fn the_logo_animation_defaults_to_decode_and_parses_none() {
    let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    assert_eq!(cfg.ui.logo_animation, "decode", "the default");
    let bare: Config = toml::from_str("[provider]\nkind = \"claude\"\n").unwrap();
    assert_eq!(
        bare.ui.logo_animation, "decode",
        "absent from an older file"
    );
    let none: Config =
        toml::from_str("[provider]\nkind = \"claude\"\n\n[ui]\nlogo_animation = \"none\"\n")
            .unwrap();
    assert_eq!(none.ui.logo_animation, "none");
    // An unknown name is not refused by the parser; the logo shows the default.
    let odd: Config =
        toml::from_str("[provider]\nkind = \"claude\"\n\n[ui]\nlogo_animation = \"sparkle\"\n")
            .unwrap();
    assert_eq!(odd.ui.logo_animation, "sparkle");
}
#[test]
fn local_path_in_found_only_when_file_exists() {
    let dir = tempfile::tempdir().unwrap();
    // No `.agent-cli/config.toml` yet.
    assert!(local_path_in(dir.path()).is_none());
    // A bare `.agent-cli` dir (no config file) is still not a match.
    std::fs::create_dir(dir.path().join(".agent-cli")).unwrap();
    assert!(local_path_in(dir.path()).is_none());
    // The file existing makes it a match, returning that exact path.
    let cfg = dir.path().join(".agent-cli").join("config.toml");
    std::fs::write(&cfg, "[provider]\nkind = \"claude\"\n").unwrap();
    assert_eq!(local_path_in(dir.path()), Some(cfg));
}

/// The project-local persona candidate is `.agent-cli/persona.md` under the
/// given directory — the path alone, with existence tested where it is used
/// (see `persona::resolve`), so a session can hold the candidate across its
/// lifetime.
#[test]
fn local_persona_candidate_is_the_project_local_path() {
    let dir = tempfile::tempdir().unwrap();
    let candidate = local_persona_candidate_in(dir.path());
    assert_eq!(candidate, dir.path().join(".agent-cli").join("persona.md"));
    assert!(candidate.is_absolute());
    // It is the sibling of the config overlay, in the same directory.
    assert_eq!(
        candidate.parent(),
        Some(dir.path().join(".agent-cli").as_path())
    );
    // The candidate does not depend on the file existing.
    assert!(!candidate.exists());
    std::fs::create_dir(dir.path().join(".agent-cli")).unwrap();
    std::fs::write(&candidate, "---\nrole: Project\n---\nbody").unwrap();
    assert_eq!(local_persona_candidate_in(dir.path()), candidate);
}

#[test]
fn one_explicit_config_replaces_the_whole_chain() {
    // A single `--config` must still mean "that file alone" — it is how an
    // isolated run is obtained, and layering a user file underneath it
    // would take that away.
    let src = resolve_path(&[PathBuf::from("/etc/agent-cli/custom.toml")]).unwrap();
    assert_eq!(
        src.chain(),
        [PathBuf::from("/etc/agent-cli/custom.toml")].as_slice()
    );
    assert_eq!(src.path(), PathBuf::from("/etc/agent-cli/custom.toml"));
    assert!(src.from_explicit);
}

#[test]
fn repeated_explicit_configs_layer_left_to_right() {
    // This is how a detached child is handed the chain its parent resolved.
    let src =
        resolve_path(&[PathBuf::from("/a/base.toml"), PathBuf::from("/b/over.toml")]).unwrap();
    assert_eq!(
        src.chain(),
        [PathBuf::from("/a/base.toml"), PathBuf::from("/b/over.toml")].as_slice()
    );
    assert_eq!(
        src.path(),
        PathBuf::from("/b/over.toml"),
        "the last one wins"
    );
    assert!(src.from_explicit);
}

#[test]
fn the_default_chain_starts_at_the_user_file() {
    // Without `--config` the user-level file is always the base layer, even
    // when it does not exist yet; a project file is added on top of it
    // rather than replacing it.
    let src = resolve_path(&[]).unwrap();
    assert!(!src.from_explicit);
    assert_eq!(src.layers.first(), Some(&default_path().unwrap()));
    assert!(!src.chain().is_empty());
}

// --- how two layers combine ---------------------------------------------

fn merged(base: &str, overlay: &str) -> Config {
    let b: toml::Value = toml::from_str(base).unwrap();
    let o: toml::Value = toml::from_str(overlay).unwrap();
    merge(b, o).try_into().unwrap()
}

#[test]
fn a_project_layer_overrides_key_by_key_without_discarding_the_rest() {
    // The whole point of layering: before it, a project file that set one
    // key silently reverted every other key to a built-in default.
    let cfg = merged(
        r#"
[provider]
kind = "claude"
[provider.claude]
model = "claude-opus-4-7"
thinking = true
[ui]
color = "always"
[runtime]
auto_approve_tools = true
"#,
        r#"
[provider]
kind = "ollama"
"#,
    );
    assert_eq!(cfg.provider.kind, "ollama", "the overlay wins");
    assert_eq!(cfg.ui.color, "always", "an untouched section survives");
    assert!(cfg.runtime.auto_approve_tools, "so does an untouched key");
    let claude = cfg.provider.claude.expect("nested table survives");
    assert_eq!(claude.model.as_deref(), Some("claude-opus-4-7"));
}

#[test]
fn nested_tables_merge_rather_than_replace() {
    let cfg = merged(
        r#"
[provider]
kind = "claude"
[provider.claude]
model = "claude-opus-4-7"
base_url = "https://api.anthropic.com"
"#,
        r#"
[provider.claude]
model = "claude-sonnet-4-5"
"#,
    );
    let claude = cfg.provider.claude.unwrap();
    assert_eq!(claude.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(
        claude.base_url.as_deref(),
        Some("https://api.anthropic.com"),
        "the key the overlay did not mention is kept"
    );
}

#[test]
fn an_array_is_replaced_by_the_overlay() {
    // `[tools] enabled` in a project file means "this tool set, here".
    // Appending would make it impossible to narrow a tool set locally.
    let cfg = merged(
        "[provider]\nkind = \"claude\"\n[tools]\nenabled = [\"bash\", \"read\", \"write\"]\n",
        "[tools]\nenabled = [\"read\"]\n",
    );
    assert_eq!(cfg.tools.enabled, vec!["read".to_string()]);
}

#[test]
fn permission_lists_union_so_a_project_cannot_delete_a_users_deny() {
    // The one exception to the array rule, and the reason for it: under
    // replacement a project directory — which the user may not have written
    // — could switch off a machine-wide deny just by redefining the list.
    let cfg = merged(
        r#"
[provider]
kind = "claude"
[permissions]
deny = ["bash(rm -rf ~/**)"]
allow = ["bash(git:*)"]
"#,
        r#"
[permissions]
deny = ["bash(curl:*)"]
allow = ["read(**)"]
"#,
    );
    assert!(
        cfg.permissions
            .deny
            .contains(&"bash(rm -rf ~/**)".to_string()),
        "the user's deny survives the project layer: {:?}",
        cfg.permissions.deny
    );
    assert!(cfg.permissions.deny.contains(&"bash(curl:*)".to_string()));
    assert_eq!(cfg.permissions.allow.len(), 2);
}

#[test]
fn a_union_does_not_duplicate_a_rule_both_layers_wrote() {
    let cfg = merged(
        "[provider]\nkind = \"claude\"\n[permissions]\ndeny = [\"read(.env*)\"]\n",
        "[permissions]\ndeny = [\"read(.env*)\", \"bash(rm:*)\"]\n",
    );
    assert_eq!(cfg.permissions.deny.len(), 2, "{:?}", cfg.permissions.deny);
}

#[test]
fn the_project_layer_sets_the_default_mode() {
    let cfg = merged(
        "[provider]\nkind = \"claude\"\n[permissions]\ndefault_mode = \"ask\"\n",
        "[permissions]\ndefault_mode = \"deny\"\n",
    );
    assert_eq!(cfg.permissions.default_mode.as_deref(), Some("deny"));
}

// --- nothing is generated that nobody asked for --------------------------

#[test]
fn a_project_file_alone_does_not_create_a_user_file() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user").join("config.toml");
    let project = dir.path().join("project").join("config.toml");
    std::fs::create_dir_all(project.parent().unwrap()).unwrap();
    std::fs::write(&project, "[provider]\nkind = \"ollama\"\n").unwrap();

    let source = ConfigSource {
        layers: vec![user.clone(), project],
        from_explicit: false,
        absent_base: false,
    };
    let cfg = load(&source).unwrap();
    assert_eq!(cfg.provider.kind, "ollama");
    assert!(
        !user.exists(),
        "a missing base layer must not be conjured into existence"
    );
}

#[test]
fn the_default_config_is_written_only_when_no_layer_exists() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("config.toml");
    let source = ConfigSource {
        layers: vec![user.clone()],
        from_explicit: false,
        absent_base: false,
    };
    let cfg = load(&source).unwrap();
    assert!(user.exists(), "the first run still gets a config file");
    assert_eq!(cfg.provider.kind, "claude-cli");
}

#[test]
fn the_default_config_is_written_through_a_link_that_leads_nowhere() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("config.toml");
    let elsewhere = dir.path().join("elsewhere.toml");
    std::os::unix::fs::symlink(&elsewhere, &user).unwrap();
    let source = ConfigSource {
        layers: vec![user.clone()],
        from_explicit: false,
        absent_base: false,
    };
    load(&source).unwrap();
    assert!(user.is_symlink());
    let written = std::fs::read_to_string(&elsewhere).unwrap();
    assert_eq!(written, DEFAULT_CONFIG);
}

#[test]
fn write_default_leaves_whatever_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a/b/config.toml");
    assert!(write_default(&path).unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_CONFIG);
    std::fs::write(&path, "mine").unwrap();
    assert!(!write_default(&path).unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");

    let link = dir.path().join("a/b/link.toml");
    std::os::unix::fs::symlink("absent.toml", &link).unwrap();
    assert!(!write_default(&link).unwrap());
    let names = std::fs::read_dir(dir.path().join("a/b")).unwrap();
    assert_eq!(names.count(), 2, "nothing else may be left there");
}

#[test]
fn write_default_does_without_hard_links_and_a_rename_that_replaces_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let refuse = |file, _: &Path| {
        let error = std::io::Error::from_raw_os_error(libc::EPERM);
        Err(tempfile::PersistError { error, file })
    };
    assert!(write_default_by(&path, refuse).unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_CONFIG);
    let names = std::fs::read_dir(dir.path()).unwrap();
    assert_eq!(names.count(), 1, "nothing else may be left there");

    // One that another process puts there at the last moment is kept.
    std::fs::remove_file(&path).unwrap();
    let too_late = |file, path: &Path| {
        std::fs::write(path, "theirs").unwrap();
        refuse(file, path)
    };
    assert!(!write_default_by(&path, too_late).unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs");
}

#[test]
fn a_file_that_cannot_be_filled_is_removed_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let full = |file: &mut std::fs::File| {
        std::io::Write::write_all(file, b"half")?;
        Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
    };
    let error = create_new(&path, full).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
    assert!(!path.exists());
}

#[test]
fn the_shipped_permissions_block_is_commented_out() {
    // A permission rule nobody wrote is exactly the mistake this cycle
    // removed from the repository; the default config must not reintroduce
    // it by shipping live rules.
    let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    assert!(cfg.permissions.deny.is_empty());
    assert!(cfg.permissions.allow.is_empty());
    assert!(cfg.permissions.default_mode.is_none());
    assert!(
        DEFAULT_CONFIG.contains("# [permissions]"),
        "the syntax should still be documented by example"
    );
}

#[test]
fn a_missing_explicit_config_is_still_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let source = ConfigSource {
        layers: vec![dir.path().join("nope.toml")],
        from_explicit: true,
        absent_base: false,
    };
    assert!(matches!(load(&source), Err(AppError::ConfigNotFound(_))));
}

#[test]
fn a_layer_that_does_not_parse_names_the_file_it_came_from() {
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("broken.toml");
    std::fs::write(&bad, "[provider\nkind = ").unwrap();
    let source = ConfigSource {
        layers: vec![bad.clone()],
        from_explicit: true,
        absent_base: false,
    };
    let err = load(&source).unwrap_err().to_string();
    assert!(
        err.contains("broken.toml"),
        "the user has to be told which layer is broken: {err}"
    );
}

#[test]
fn permissions_default_to_an_empty_section() {
    let cfg: Config = toml::from_str("[provider]\nkind = \"claude\"\n").unwrap();
    assert!(cfg.permissions.deny.is_empty());
    assert!(cfg.permissions.allow.is_empty());
    assert!(cfg.permissions.default_mode.is_none());
}

#[test]
fn parse_default_config() {
    let cfg: Config = toml::from_str(DEFAULT_CONFIG).expect("default config must parse");
    assert_eq!(cfg.provider.kind, "claude-cli", "needs no API key");
    assert!(cfg.provider.claude.is_some());
    assert!(cfg.provider.ollama.is_some());
    assert!(cfg.provider.llamacpp.is_some());
    assert_eq!(cfg.tools.enabled.len(), 12);
    assert_eq!(cfg.tools.bash.timeout_ms, 120_000);
    assert_eq!(cfg.runtime.commands_dir, ".agent-cli/commands");
}

#[test]
fn runtime_commands_dir_default() {
    assert_eq!(RuntimeConfig::default().commands_dir, ".agent-cli/commands");
}

#[test]
fn default_config_has_no_mcp_servers() {
    // The shipped default only comments out [mcp], so the section is empty.
    let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    assert!(cfg.mcp.servers.is_empty());
    assert!(cfg.mcp.init_timeout_ms.is_none());
}

#[test]
fn parses_mcp_servers_with_defaults() {
    let toml_src = r#"
[provider]
kind = "claude"

[mcp]
init_timeout_ms = 9000

[[mcp.servers]]
name = "filesystem"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
env = { EXAMPLE = "1" }
cwd = "/tmp"

[[mcp.servers]]
name = "disabled-one"
command = "foo"
enabled = false
"#;
    let cfg: Config = toml::from_str(toml_src).unwrap();
    assert_eq!(cfg.mcp.init_timeout_ms, Some(9000));
    assert_eq!(cfg.mcp.servers.len(), 2);

    let fs = &cfg.mcp.servers[0];
    assert_eq!(fs.name, "filesystem");
    assert_eq!(fs.command, "npx");
    assert_eq!(fs.args.len(), 3);
    assert_eq!(fs.env.get("EXAMPLE").map(String::as_str), Some("1"));
    assert_eq!(fs.cwd.as_deref(), Some("/tmp"));
    assert!(fs.enabled, "enabled defaults to true");
    assert!(fs.transport.is_none());

    let disabled = &cfg.mcp.servers[1];
    assert!(!disabled.enabled);
    assert!(disabled.args.is_empty());
}

#[test]
fn parses_http_mcp_server() {
    let toml_src = r#"
[provider]
kind = "claude"

[[mcp.servers]]
name        = "remote"
transport   = "http"
url         = "https://example.com/mcp"
headers     = { X-Example = "1" }
api_key_env = "REMOTE_MCP_TOKEN"
"#;
    let cfg: Config = toml::from_str(toml_src).unwrap();
    assert_eq!(cfg.mcp.servers.len(), 1);
    let s = &cfg.mcp.servers[0];
    assert_eq!(s.transport.as_deref(), Some("http"));
    assert_eq!(s.url.as_deref(), Some("https://example.com/mcp"));
    assert_eq!(s.headers.get("X-Example").map(String::as_str), Some("1"));
    assert_eq!(s.api_key_env.as_deref(), Some("REMOTE_MCP_TOKEN"));
    // http servers need no command; it defaults to empty.
    assert!(s.command.is_empty());
    assert!(s.enabled);
}

#[test]
fn config_with_custom_commands_dir() {
    let toml_src = r#"
[provider]
kind = "claude"
[runtime]
commands_dir = "/tmp/cmds"
"#;
    let cfg: Config = toml::from_str(toml_src).unwrap();
    assert_eq!(cfg.runtime.commands_dir, "/tmp/cmds");
}

#[test]
fn config_without_commands_dir_uses_default() {
    let toml_src = r#"
[provider]
kind = "claude"
"#;
    let cfg: Config = toml::from_str(toml_src).unwrap();
    assert_eq!(cfg.runtime.commands_dir, ".agent-cli/commands");
}

/// Iteration-cap boundary (upper limit): TOML with `max_tool_iterations` set to
/// `u32::MAX` parses successfully and the value is preserved. We don't actually loop
/// 4 billion times (parse success alone guarantees that true unlimited is disallowed
/// but practically unlimited is achievable).
#[test]
fn max_tool_iterations_accepts_u32_max() {
    let toml_src = r#"
[provider]
kind = "claude"
[provider.claude]
api_key_env = "ANTHROPIC_API_KEY"
[runtime]
max_tool_iterations = 4294967295
"#;
    let cfg: Config = toml::from_str(toml_src).expect("u32::MAX must parse");
    assert_eq!(cfg.runtime.max_tool_iterations, u32::MAX);
}

/// `[ui] show_thinking` string parsing. Verify the 3 known values
/// (`hidden`/`collapsed`/`expanded`) and unknown-value fallback.
#[test]
fn show_thinking_mode_parses_known_values() {
    for (raw, expected) in [
        ("hidden", ShowThinkingMode::Hidden),
        ("collapsed", ShowThinkingMode::Collapsed),
        ("expanded", ShowThinkingMode::Expanded),
    ] {
        let ui = UiConfig {
            show_thinking: raw.into(),
            ..UiConfig::default()
        };
        assert_eq!(ui.show_thinking_mode(), expected, "raw={raw}");
    }
}

#[test]
fn show_thinking_mode_unknown_value_falls_back_to_collapsed() {
    let ui = UiConfig {
        show_thinking: "verbose".into(),
        ..UiConfig::default()
    };
    assert_eq!(ui.show_thinking_mode(), ShowThinkingMode::Collapsed);
    // Unspecified (default) also equals Collapsed.
    assert_eq!(
        UiConfig::default().show_thinking_mode(),
        ShowThinkingMode::Collapsed
    );
}

/// `[ui] show_progress` defaults to true, so a config file written before
/// the progress indicator existed keeps working and shows it.
#[test]
fn show_progress_defaults_to_enabled() {
    assert!(UiConfig::default().show_progress);
    let cfg: Config = toml::from_str(tests_default_config()).unwrap();
    assert!(cfg.ui.show_progress, "absent key must default to true");
    let off: Config = toml::from_str(
        r#"
[provider]
kind = "ollama"

[ui]
show_progress = false
"#,
    )
    .unwrap();
    assert!(!off.ui.show_progress);
}

/// `[ui] show_tool_results` defaults to true, so a config file written
/// before the key existed keeps printing the tool lines.
#[test]
fn show_tool_results_defaults_to_enabled() {
    assert!(UiConfig::default().show_tool_results);
    let cfg: Config = toml::from_str(tests_default_config()).unwrap();
    assert!(cfg.ui.show_tool_results, "absent key must default to true");
    let off: Config = toml::from_str(
        r#"
[provider]
kind = "ollama"

[ui]
show_tool_results = false
"#,
    )
    .unwrap();
    assert!(!off.ui.show_tool_results);
}

/// The wheel scrollback is on by default and keeps 2000 lines, so a config
/// file written before the keys existed behaves as the feature intends.
#[test]
fn the_scrollback_keys_default_to_enabled_and_two_thousand_lines() {
    assert!(UiConfig::default().mouse_scroll);
    assert_eq!(UiConfig::default().scrollback_lines, 2000);
    let cfg: Config = toml::from_str(tests_default_config()).unwrap();
    assert!(cfg.ui.mouse_scroll, "absent key must default to on");
    assert_eq!(cfg.ui.scrollback_lines, 2000);
    let off: Config = toml::from_str(
        r#"
[provider]
kind = "ollama"

[ui]
mouse_scroll = false
scrollback_lines = 0
"#,
    )
    .unwrap();
    assert!(!off.ui.mouse_scroll);
    assert_eq!(
        off.ui.scrollback_lines, 0,
        "zero keeps no transcript, which also disables the wheel"
    );
    let sized: Config = toml::from_str(
        r#"
[provider]
kind = "ollama"

[ui]
scrollback_lines = 500
"#,
    )
    .unwrap();
    assert_eq!(sized.ui.scrollback_lines, 500);
    assert!(sized.ui.mouse_scroll, "the other key keeps its default");
}

/// `[spawn]` bounds what the `spawn` tool may create; an absent section
/// means the shipped defaults.
#[test]
fn the_spawn_section_defaults_to_four_children_and_depth_two() {
    let d = SpawnConfig::default();
    assert_eq!(d.max_children, 4);
    assert_eq!(d.max_depth, 2);

    let cfg: Config = toml::from_str(tests_default_config()).unwrap();
    assert_eq!(cfg.spawn.max_children, 4, "an absent section uses defaults");
    assert_eq!(cfg.spawn.max_depth, 2);

    let tuned: Config = toml::from_str(
        r#"
[provider]
kind = "ollama"

[spawn]
max_children = 1
max_depth = 0
"#,
    )
    .unwrap();
    assert_eq!(tuned.spawn.max_children, 1);
    assert_eq!(tuned.spawn.max_depth, 0);

    // A partial section keeps the other default.
    let partial: Config = toml::from_str(
        r#"
[provider]
kind = "ollama"

[spawn]
max_children = 8
"#,
    )
    .unwrap();
    assert_eq!(partial.spawn.max_children, 8);
    assert_eq!(partial.spawn.max_depth, 2);
}

/// The `[shell]` section is absent from older config files and must come
/// up with the feature on and the same limits as `[tools.bash]`.
#[test]
fn the_shell_section_defaults_to_enabled_with_bash_like_limits() {
    let d = ShellConfig::default();
    assert!(d.enabled);
    assert!(d.context);
    assert_eq!(d.timeout_ms, 120_000);
    assert_eq!(d.max_output_kb, 256);

    let cfg: Config = toml::from_str(tests_default_config()).unwrap();
    assert!(cfg.shell.enabled, "an absent section must default to on");
    assert_eq!(cfg.shell.timeout_ms, 120_000);

    let tuned: Config = toml::from_str(
        r#"
[provider]
kind = "ollama"

[shell]
enabled = false
timeout_ms = 5000
max_output_kb = 8
context = false
"#,
    )
    .unwrap();
    assert!(!tuned.shell.enabled);
    assert!(!tuned.shell.context);
    assert_eq!(tuned.shell.timeout_ms, 5_000);
    assert_eq!(tuned.shell.max_output_kb, 8);

    // A partial section keeps the other defaults.
    let partial: Config = toml::from_str(
        r#"
[provider]
kind = "ollama"

[shell]
timeout_ms = 1000
"#,
    )
    .unwrap();
    assert_eq!(partial.shell.timeout_ms, 1_000);
    assert!(partial.shell.enabled);
    assert_eq!(partial.shell.max_output_kb, 256);
}

/// `[ui] color` defaults to `"auto"`, so a config file written before the
/// colour scheme existed keeps working; unknown values fall back to it.
#[test]
fn color_defaults_to_auto_and_parses_known_values() {
    assert_eq!(UiConfig::default().color_mode(), ColorMode::Auto);
    let cfg: Config = toml::from_str(tests_default_config()).unwrap();
    assert_eq!(
        cfg.ui.color_mode(),
        ColorMode::Auto,
        "absent key must default to auto"
    );
    for (raw, expected) in [
        ("always", ColorMode::Always),
        ("never", ColorMode::Never),
        ("auto", ColorMode::Auto),
        ("chartreuse", ColorMode::Auto),
    ] {
        let ui = UiConfig {
            color: raw.into(),
            ..UiConfig::default()
        };
        assert_eq!(ui.color_mode(), expected, "value {raw:?}");
    }
    let never: Config = toml::from_str(
        r#"
[provider]
kind = "ollama"

[ui]
color = "never"
"#,
    )
    .unwrap();
    assert_eq!(never.ui.color_mode(), ColorMode::Never);
}

/// Default value of `max_tool_iterations` is 24 (raised from 8 on 2026-05-03).
/// Omitting the `[runtime]` section also yields the same default.
#[test]
fn max_tool_iterations_default_is_24() {
    let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    assert_eq!(cfg.runtime.max_tool_iterations, 24);

    let minimal = r#"
[provider]
kind = "claude"
[provider.claude]
api_key_env = "ANTHROPIC_API_KEY"
"#;
    let cfg2: Config = toml::from_str(minimal).unwrap();
    assert_eq!(cfg2.runtime.max_tool_iterations, 24);
}

#[test]
fn override_provider_and_model() {
    let mut cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    cfg.apply_overrides(Some("ollama"), Some("glm-5.1:cloud"));
    assert_eq!(cfg.provider.kind, "ollama");
    assert_eq!(
        cfg.provider.ollama.as_ref().and_then(|p| p.model.clone()),
        Some("glm-5.1:cloud".into())
    );
}

#[test]
fn mask_api_key_handles_edge_cases() {
    // Empty string: returns empty as-is (caller distinguishes "not set" via Option)
    assert_eq!(mask_api_key(""), "");
    // Short key: always returns *** to avoid leaking length
    assert_eq!(mask_api_key("abc"), "***");
    assert_eq!(mask_api_key("1234567"), "***");
    // 8+ characters: first 4 + ... + last 4
    assert_eq!(mask_api_key("12345678"), "1234...5678");
    assert_eq!(mask_api_key("sk-ant-api03-XYZ-abcdef"), "sk-a...cdef");
    // Also works with typical Anthropic key length (~108 chars)
    let long: String = "sk-ant-"
        .chars()
        .chain(std::iter::repeat_n('x', 100))
        .chain("nQAA".chars())
        .collect();
    let masked = mask_api_key(&long);
    assert!(masked.starts_with("sk-a..."));
    assert!(masked.ends_with("nQAA"));
}

#[test]
fn persona_overrides_apply_to_active_provider() {
    let mut cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    cfg.apply_overrides(Some("ollama"), None);
    cfg.apply_persona_overrides(Some("custom-model"), Some(0.4));
    let entry = cfg.provider.ollama.as_ref().expect("ollama entry");
    assert_eq!(entry.model.as_deref(), Some("custom-model"));
    assert_eq!(entry.temperature, Some(0.4));
}

/// Documentation consistency check: verify that the 3 complete sample configs from
/// `doc/config.md` parse as `Config`.
#[test]
fn doc_config_md_full_samples_parse() {
    let minimal = r#"
[provider]
kind = "claude"

[provider.claude]
api_key_env = "ANTHROPIC_API_KEY"
"#;
    let recommended = r#"
[provider]
kind = "claude"

[provider.claude]
api_key_env = "ANTHROPIC_API_KEY"
model       = "claude-opus-4-7"
thinking    = true

[provider.ollama]
model    = "glm-5.1:cloud"
base_url = "http://127.0.0.1:11434"

[runtime]
auto_approve_tools = false
log_dir            = "~/.local/share/agent-cli/logs"

[tools]
enabled = ["bash", "read", "write", "send_to", "list_agents", "stop_agent", "monitor", "edit", "glob", "grep", "websearch", "webfetch"]

[tools.bash]
timeout_ms    = 120000
max_output_kb = 512

[ui]
show_thinking = "collapsed"
"#;
    let full = r#"
[provider]
kind = "claude"

[provider.claude]
api_key_env = "ANTHROPIC_API_KEY"
model       = "claude-opus-4-7"
base_url    = "https://api.anthropic.com"
thinking    = true

[provider.codex]
api_key_env = "OPENAI_API_KEY"
model       = "gpt-4.1"
base_url    = "https://api.openai.com/v1"

[provider.ollama]
model    = "glm-5.1:cloud"
base_url = "http://127.0.0.1:11434"

[provider."llama.cpp"]
model    = "default"
base_url = "http://127.0.0.1:8080"

[runtime]
auto_approve_tools = false
log_dir            = "~/.local/share/agent-cli/logs"
registry_dir       = "/tmp/agent-cli"
agents_dir         = "~/.config/agent-cli/agents"
persona_file       = ""

[tools]
enabled = ["bash", "read", "write", "send_to", "list_agents", "stop_agent", "monitor", "edit", "glob", "grep", "websearch", "webfetch"]

[tools.bash]
timeout_ms    = 120000
max_output_kb = 256

[ui]
show_thinking = "expanded"
"#;
    for (label, body) in [
        ("minimal", minimal),
        ("recommended", recommended),
        ("full", full),
    ] {
        let cfg: Config = toml::from_str(body)
            .unwrap_or_else(|e| panic!("doc config sample '{label}' failed to parse: {e}"));
        assert!(
            !cfg.provider.kind.is_empty(),
            "{label}: provider.kind missing"
        );
    }
}

/// Verify `tools.enabled` names match the implemented tools (prevent typos).
#[test]
fn enabled_tool_names_match_implementation() {
    let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    let known = [
        "bash",
        "read",
        "write",
        "send_to",
        "spawn",
        "list_agents",
        "stop_agent",
        "monitor",
        "edit",
        "glob",
        "grep",
        "websearch",
        "webfetch",
    ];
    for name in &cfg.tools.enabled {
        assert!(
            known.contains(&name.as_str()),
            "unknown tool name in DEFAULT_CONFIG: {name}"
        );
    }
}

#[test]
fn claude_code_section_parses_every_key() {
    let toml_src = r#"
[provider]
kind = "claude-cli"

[provider.claude-cli]
bin                = "/opt/bin/claude"
model              = "opus"
mode               = "gateway"
transport          = "oneshot"
session            = "ephemeral"
tools              = ["Bash", "Read"]
allowed_tools      = ["Bash(git *)"]
disallowed_tools   = ["WebFetch"]
agent_tools        = ["send_to", "mcp"]
permission_mode    = "acceptEdits"
turn_timeout_secs  = 120
max_budget_usd     = 0.5
system_prompt_mode = "replace"
extra_args         = ["--add-dir", "/tmp"]
"#;
    let cfg: Config = toml::from_str(toml_src).unwrap();
    let entry = cfg.provider.claude_code.as_ref().expect("section parsed");
    assert_eq!(entry.bin.as_deref(), Some("/opt/bin/claude"));
    assert_eq!(entry.model.as_deref(), Some("opus"));
    assert_eq!(entry.mode.as_deref(), Some("gateway"));
    assert_eq!(entry.transport.as_deref(), Some("oneshot"));
    assert_eq!(entry.session.as_deref(), Some("ephemeral"));
    assert_eq!(entry.tools.as_ref().unwrap(), &["Bash", "Read"]);
    assert_eq!(entry.allowed_tools.as_ref().unwrap()[0], "Bash(git *)");
    assert_eq!(entry.disallowed_tools.as_ref().unwrap()[0], "WebFetch");
    assert_eq!(entry.agent_tools.as_ref().unwrap(), &["send_to", "mcp"]);
    assert_eq!(entry.permission_mode.as_deref(), Some("acceptEdits"));
    assert_eq!(entry.turn_timeout_secs, Some(120));
    assert_eq!(entry.max_budget_usd, Some(0.5));
    assert_eq!(entry.system_prompt_mode.as_deref(), Some("replace"));
    assert_eq!(entry.extra_args.as_ref().unwrap()[1], "/tmp");
}

#[test]
fn agent_tools_tells_unset_from_empty_and_is_replaced_as_a_whole() {
    let read = |src: &str| -> Option<Vec<String>> {
        let cfg: Config = toml::from_str(src).unwrap();
        cfg.provider.codex_code.unwrap().agent_tools
    };
    let head = "[provider]\nkind = \"codex-cli\"\n[provider.codex-cli]\n";
    assert_eq!(read(head), None);
    assert_eq!(read(&format!("{head}agent_tools = []")), Some(vec![]));

    let base = toml::from_str(&format!("{head}agent_tools = [\"all\"]")).unwrap();
    let over = toml::from_str("[provider.codex-cli]\nagent_tools = [\"read\"]").unwrap();
    let cfg: Config = merge(base, over).try_into().unwrap();
    let entry = cfg.provider.codex_code.unwrap();
    assert_eq!(entry.agent_tools.unwrap(), ["read"]);
}

#[test]
fn agent_tools_has_a_default_only_with_a_person_at_the_prompt() {
    let of = |at_prompt, written: Option<Vec<String>>| {
        let start = Start {
            at_prompt,
            ..Start::default()
        };
        let entry = ProviderEntry {
            agent_tools: written,
            ..ProviderEntry::default()
        };
        start.cli_entry(Some(&entry)).agent_tools
    };
    let written = Some(vec!["bash".to_string()]);
    for at_prompt in [true, false] {
        assert_eq!(of(at_prompt, written.clone()), written);
        assert_eq!(of(at_prompt, Some(vec![])), Some(vec![]));
    }
    assert_eq!(of(true, None), None);
    assert_eq!(of(false, None), Some(vec![]));
    assert_eq!(Start::default().cli_entry(None).agent_tools, Some(vec![]));
}

#[test]
fn provider_entry_resolves_claude_code() {
    let toml_src = r#"
[provider]
kind = "claude-cli"

[provider.claude-cli]
model = "opus"
"#;
    let mut cfg: Config = toml::from_str(toml_src).unwrap();
    assert_eq!(
        cfg.provider_entry("claude-cli")
            .and_then(|e| e.model.as_deref()),
        Some("opus")
    );
    cfg.provider_entry_mut("claude-cli").unwrap().model = Some("sonnet".into());
    assert_eq!(
        cfg.provider.claude_code.as_ref().unwrap().model.as_deref(),
        Some("sonnet"),
        "the claude-cli entry, not another backend's, must be mutated"
    );
}

#[test]
fn config_without_claude_code_section_is_unaffected() {
    let toml_src = r#"
[provider]
kind = "ollama"

[provider.ollama]
model = "glm-5.1:cloud"
"#;
    let cfg: Config = toml::from_str(toml_src).unwrap();
    assert!(cfg.provider.claude_code.is_none());
    assert!(cfg.provider_entry("claude-cli").is_none());
    assert_eq!(
        cfg.provider_entry("ollama")
            .and_then(|e| e.model.as_deref()),
        Some("glm-5.1:cloud")
    );
}

#[test]
fn default_config_documents_claude_code() {
    let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    // The shipped block is all comments, so the table is present but empty:
    // every key falls back to its documented default.
    let entry = cfg.provider.claude_code.as_ref().expect("section present");
    assert!(entry.bin.is_none());
    assert!(entry.mode.is_none());
    assert!(DEFAULT_CONFIG.contains("\"claude-cli\""));
}

#[test]
fn provider_entry_opencode_go_returns_opencode_entry() {
    let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    let entry = cfg.provider_entry("opencode-go");
    assert!(
        entry.is_some(),
        "opencode-go should resolve to opencode entry"
    );
    assert_eq!(
        entry.unwrap().model.as_deref(),
        Some("claude-sonnet-4-5"),
        "opencode-go should share the opencode entry"
    );
}

#[test]
fn provider_entry_mut_opencode_go_returns_opencode_entry() {
    let mut cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    let entry = cfg.provider_entry_mut("opencode-go");
    assert!(
        entry.is_some(),
        "opencode-go should resolve to opencode entry_mut"
    );
    let entry = entry.unwrap();
    entry.model = Some("custom-model".to_string());
    assert_eq!(
        cfg.provider.opencode.as_ref().unwrap().model.as_deref(),
        Some("custom-model"),
        "opencode-go should mutate the opencode entry"
    );
}

#[test]
fn apply_opencode_go_defaults_minimal_config() {
    let toml_src = r#"
[provider]
kind = "opencode-go"

[provider.opencode]
api_key_env = "OPENCODE_API_KEY"
"#;
    let mut cfg: Config = toml::from_str(toml_src).unwrap();
    cfg.apply_opencode_go_defaults();
    assert_eq!(cfg.provider.kind, "opencode");
    let entry = cfg.provider.opencode.as_ref().unwrap();
    assert_eq!(
        entry.base_url.as_deref(),
        Some("https://opencode.ai/zen/go/v1")
    );
    assert_eq!(entry.api.as_deref(), Some("openai"));
    assert_eq!(entry.model.as_deref(), Some("qwen3.8-max"));
    assert_eq!(entry.api_key_env.as_deref(), Some("OPENCODE_API_KEY"));
}

#[test]
fn apply_opencode_go_defaults_all_defaults_applied() {
    let toml_src = r#"
[provider]
kind = "opencode-go"
"#;
    let mut cfg: Config = toml::from_str(toml_src).unwrap();
    cfg.apply_opencode_go_defaults();
    assert_eq!(cfg.provider.kind, "opencode");
    let entry = cfg.provider.opencode.as_ref().unwrap();
    assert_eq!(
        entry.base_url.as_deref(),
        Some("https://opencode.ai/zen/go/v1")
    );
    assert_eq!(entry.api.as_deref(), Some("openai"));
    assert_eq!(entry.model.as_deref(), Some("qwen3.8-max"));
    assert_eq!(entry.api_key_env.as_deref(), Some("OPENCODE_API_KEY"));
}

#[test]
fn apply_opencode_go_defaults_model_is_served_by_the_go_endpoint() {
    // The Go endpoint serves open-weight models only; a `claude-*` default
    // cannot complete a turn there ("Model ... is not supported").
    let mut cfg: Config = toml::from_str("[provider]\nkind = \"opencode-go\"\n").unwrap();
    cfg.apply_opencode_go_defaults();
    let entry = cfg.provider.opencode.as_ref().unwrap();
    let model = entry.model.as_deref().unwrap();
    assert!(
        !model.starts_with("claude-"),
        "go default model must not be a claude-* id, got {model}"
    );
}

#[test]
fn opencode_session_id_parses_and_defaults_to_none() {
    let toml_src = r#"
[provider]
kind = "opencode"

[provider.opencode]
session_id = "ses_pinned"
"#;
    let cfg: Config = toml::from_str(toml_src).unwrap();
    assert_eq!(
        cfg.provider
            .opencode
            .as_ref()
            .unwrap()
            .session_id
            .as_deref(),
        Some("ses_pinned")
    );
    let bare: Config =
        toml::from_str("[provider]\nkind = \"opencode\"\n\n[provider.opencode]\n").unwrap();
    assert!(bare
        .provider
        .opencode
        .as_ref()
        .unwrap()
        .session_id
        .is_none());
}

/// The generated file names a local server and its model; with it, kind and key
/// have to be enough for the Go endpoint all the same.
#[test]
fn apply_opencode_go_defaults_replaces_the_generated_local_values() {
    let mut cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    cfg.apply_overrides(Some("opencode-go"), None);
    cfg.apply_opencode_go_defaults();
    let entry = cfg.provider.opencode.as_ref().unwrap();
    assert_eq!(
        entry.base_url.as_deref(),
        Some("https://opencode.ai/zen/go/v1")
    );
    assert_eq!(entry.model.as_deref(), Some("qwen3.8-max"));

    // A value of the user's own wins, each for itself.
    let mut cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    cfg.apply_overrides(Some("opencode-go"), Some("glm-5"));
    cfg.apply_opencode_go_defaults();
    let entry = cfg.provider.opencode.as_ref().unwrap();
    assert_eq!(entry.model.as_deref(), Some("glm-5"));
    assert_eq!(
        entry.base_url.as_deref(),
        Some("https://opencode.ai/zen/go/v1")
    );
}

#[test]
fn apply_opencode_go_defaults_preserves_explicit_values() {
    let toml_src = r#"
[provider]
kind = "opencode-go"

[provider.opencode]
api_key_env = "MY_CUSTOM_KEY"
model       = "gpt-5"
base_url    = "https://custom.example.com/v1"
api         = "openai"
"#;
    let mut cfg: Config = toml::from_str(toml_src).unwrap();
    cfg.apply_opencode_go_defaults();
    assert_eq!(cfg.provider.kind, "opencode");
    let entry = cfg.provider.opencode.as_ref().unwrap();
    assert_eq!(entry.api_key_env.as_deref(), Some("MY_CUSTOM_KEY"));
    assert_eq!(entry.model.as_deref(), Some("gpt-5"));
    assert_eq!(
        entry.base_url.as_deref(),
        Some("https://custom.example.com/v1")
    );
    assert_eq!(entry.api.as_deref(), Some("openai"));
}

// ── The strata alias (kind = "strata" → codex with Strata defaults) ──────

#[test]
fn apply_strata_defaults_minimal_config() {
    let toml_src = r#"
[provider]
kind = "strata"
"#;
    let mut cfg: Config = toml::from_str(toml_src).unwrap();
    cfg.apply_codex_wire_defaults();
    // The kind stays "strata": the alias keeps its own name everywhere
    // the provider is displayed (banner, registry, errors).
    assert_eq!(cfg.provider.kind, "strata");
    let entry = cfg.provider.strata.as_ref().unwrap();
    assert_eq!(entry.base_url.as_deref(), Some("http://127.0.0.1:8080/v1"));
    assert_eq!(entry.model.as_deref(), Some("strata"));
    assert_eq!(
        entry.api_key_env, None,
        "a strata connection carries no key by default"
    );
    // The codex table is untouched by the alias resolution.
    assert!(cfg.provider.codex.is_none());
}

#[test]
fn a_model_override_reaches_the_strata_entry() {
    // With and without a `[provider.strata]` table.
    for table in ["", "[provider.strata]\nmodel = \"from-file\"\n"] {
        let mut cfg: Config =
            toml::from_str(&format!("[provider]\nkind = \"codex\"\n{table}")).unwrap();
        cfg.apply_overrides(Some("strata"), Some("from-flag"));
        cfg.apply_codex_wire_defaults();
        let provider = crate::ai::build(&mut cfg, &ConfigSource::default()).unwrap();
        assert_eq!(provider.model(), "from-flag");
        assert_eq!(
            cfg.provider_entry("strata")
                .and_then(|e| e.model.as_deref()),
            Some("from-flag")
        );
    }
}

#[test]
fn strata_alias_never_inherits_the_codex_table_s_key() {
    // The reported failure: a file that carries `[provider.codex]` with
    // `api_key_env` (the documented codex shape) plus `kind = "strata"`
    // built the alias on top of the codex table, so the keyless alias
    // inherited `OPENAI_API_KEY` and died at the OpenAI key gate. The
    // alias composes from `[provider.strata]` plus the strata defaults
    // only — no field of a `[provider.codex]` table may leak in.
    let toml_src = r#"
[provider]
kind = "strata"

[provider.codex]
model       = "gpt-4.1"
api_key_env = "OPENAI_API_KEY"
base_url    = "https://api.openai.com/v1"
"#;
    let mut cfg: Config = toml::from_str(toml_src).unwrap();
    cfg.apply_codex_wire_defaults();
    // The kind stays "strata" (the alias must display as strata) and the
    // keyless defaults land in the strata slot, never in the codex table.
    assert_eq!(cfg.provider.kind, "strata");
    let entry = cfg.provider.strata.as_ref().unwrap();
    assert_eq!(entry.base_url.as_deref(), Some("http://127.0.0.1:8080/v1"));
    assert_eq!(entry.model.as_deref(), Some("strata"));
    assert!(
        entry.api_key_env.is_none(),
        "the alias must not inherit the codex table's key: {:?}",
        entry.api_key_env
    );
    // The codex table is the user's own data and stays untouched in its
    // slot — the alias resolves entirely from the strata slot, whose
    // defaults are the only fields written (asserted above).
    let _ = &cfg.provider.codex;
    // An explicit `[provider.strata]` still overrides, and a keyed
    // strata exposure is the user's own election.
    let toml_keyed = r#"
[provider]
kind = "strata"

[provider.codex]
api_key_env = "OPENAI_API_KEY"

[provider.strata]
api_key_env = "STRATA_API_KEY"
"#;
    let mut cfg2: Config = toml::from_str(toml_keyed).unwrap();
    cfg2.apply_codex_wire_defaults();
    let entry2 = cfg2.provider.strata.as_ref().unwrap();
    assert_eq!(entry2.api_key_env.as_deref(), Some("STRATA_API_KEY"));
}

// ── The other kinds on the codex wire: maya and coralbricks ──────────────

const CORAL_MODEL: &str = "coralbricks/glm-5.4-value";
const CORAL_URL: &str = "https://inference.coralbricks.ai/v1";

/// A configuration that selects `kind`; `more` are further lines.
fn selecting(kind: &str, more: &str) -> Config {
    toml::from_str(&format!("[provider]\nkind = \"{kind}\"\n{more}")).unwrap()
}

/// `model`, `base_url` and `api_key_env` of the section of the selected kind.
fn connection(cfg: &Config) -> [Option<&str>; 3] {
    let entry = cfg.provider_entry(&cfg.provider.kind).unwrap();
    [&entry.model, &entry.base_url, &entry.api_key_env].map(|v| v.as_deref())
}

#[test]
fn the_kind_alone_selects_maya_and_coralbricks() {
    for (kind, expected) in [
        (
            "maya",
            [Some("maya"), Some("http://127.0.0.1:8080/v1"), None],
        ),
        (
            "coralbricks",
            [
                Some(CORAL_MODEL),
                Some(CORAL_URL),
                Some("CORALBRICKS_API_KEY"),
            ],
        ),
    ] {
        for section in [String::new(), format!("[provider.{kind}]\n")] {
            let mut cfg = selecting(kind, &section);
            cfg.apply_codex_wire_defaults();
            assert_eq!(cfg.provider.kind, kind);
            assert_eq!(connection(&cfg), expected);
        }
    }
}

#[test]
fn each_key_of_maya_and_coralbricks_can_be_written() {
    for kind in ["maya", "coralbricks"] {
        let mut cfg = selecting(kind, "");
        cfg.apply_codex_wire_defaults();
        let defaults = connection(&cfg).map(|v| v.map(str::to_string));
        for (at, key) in ["model", "base_url", "api_key_env"].iter().enumerate() {
            let mut cfg = selecting(kind, &format!("[provider.{kind}]\n{key} = \"own\"\n"));
            cfg.apply_codex_wire_defaults();
            let mut expected = defaults.clone();
            expected[at] = Some("own".to_string());
            assert_eq!(
                connection(&cfg).map(|v| v.map(str::to_string)),
                expected,
                "{kind} {key}"
            );
        }
    }
}

#[test]
fn a_model_override_reaches_the_section_of_maya_and_coralbricks() {
    for kind in ["maya", "coralbricks"] {
        for table in [
            String::new(),
            format!("[provider.{kind}]\nmodel = \"from-file\"\n"),
        ] {
            let mut cfg = selecting("codex", &table);
            cfg.apply_overrides(Some(kind), Some("from-flag"));
            cfg.apply_codex_wire_defaults();
            assert_eq!(connection(&cfg)[0], Some("from-flag"), "{kind}");
            cfg.apply_persona_overrides(Some("from-persona"), None);
            assert_eq!(connection(&cfg)[0], Some("from-persona"), "{kind}");
            assert!(cfg.provider.codex.is_none());
        }
    }
}

#[test]
fn no_kind_on_the_codex_wire_reads_the_section_of_another() {
    let kinds = ["codex", "strata", "maya", "coralbricks"];
    for kind in &kinds[1..] {
        let others: String = kinds
            .iter()
            .filter(|other| *other != kind)
            .map(|other| {
                format!(
                    "[provider.{other}]\nmodel = \"x\"\nbase_url = \"http://x\"\n\
                     api_key_env = \"X\"\ntemperature = 0.5\n"
                )
            })
            .collect();
        let section = |more: &str| {
            let mut cfg = selecting(kind, more);
            cfg.apply_codex_wire_defaults();
            toml::Value::try_from(cfg.provider_entry(kind).unwrap()).unwrap()
        };
        assert_eq!(section(&others), section(""), "{kind}");
    }
    // Nor does codex, which has to have a section of its own.
    let mut cfg = selecting("codex", "[provider.maya]\n[provider.coralbricks]\n");
    assert!(crate::ai::build(&mut cfg, &ConfigSource::default()).is_err());
}

#[test]
fn apply_opencode_go_defaults_noop_for_opencode() {
    let mut cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
    cfg.apply_overrides(Some("claude"), None);
    let kind_before = cfg.provider.kind.clone();
    cfg.apply_opencode_go_defaults();
    assert_eq!(
        cfg.provider.kind, kind_before,
        "no-op for non-opencode-go kind"
    );
}

// ── Per-layer alias normalization (the `duplicate field` failure) ────────
//
// serde rejects a table carrying both spellings of one aliased field, and
// the layered merge matches keys by name before deserialization — so a
// base `[tools.bash]` plus an overlay `[tools.shell]` used to fail with
// `duplicate field `bash` in `tools``. Each layer is now normalized to the
// canonical spellings before the merge; the tests pin the whole matrix.

/// The provider section every test config needs.
const PROVIDER: &str = "[provider]\nkind = \"claude\"\n";

fn layer(tools_bash: &str, tools_shell: &str) -> String {
    let mut s = PROVIDER.to_string();
    if !tools_bash.is_empty() {
        s.push_str("\n[tools.bash]\n");
        s.push_str(tools_bash);
    }
    if !tools_shell.is_empty() {
        s.push_str("\n[tools.shell]\n");
        s.push_str(tools_shell);
    }
    s
}

fn parse(toml_src: &str) -> toml::Value {
    toml::from_str(toml_src).unwrap()
}

fn load_layers(base: &str, overlay: &str) -> Config {
    load(&ConfigSource {
        layers: vec![PathBuf::from(base), PathBuf::from(overlay)],
        from_explicit: true,
        absent_base: false,
    })
    .unwrap()
}

#[test]
fn the_reported_shape_loads_and_the_overlay_wins() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.toml");
    let over = dir.path().join("overlay.toml");
    std::fs::write(&base, layer("timeout_ms    = 60000", "")).unwrap();
    std::fs::write(&over, layer("", "timeout_ms    = 300000")).unwrap();
    let cfg = load_layers(base.to_str().unwrap(), over.to_str().unwrap());
    assert_eq!(cfg.tools.bash.timeout_ms, 300_000);
    assert_eq!(cfg.tools.bash.max_output_kb, 256); // the base's, kept
}

#[test]
fn the_reverse_order_loads_and_the_overlay_wins() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.toml");
    let over = dir.path().join("overlay.toml");
    std::fs::write(&base, layer("", "timeout_ms    = 60000")).unwrap();
    std::fs::write(&over, layer("timeout_ms    = 300000", "")).unwrap();
    let cfg = load_layers(base.to_str().unwrap(), over.to_str().unwrap());
    assert_eq!(cfg.tools.bash.timeout_ms, 300_000);
}

#[test]
fn one_file_carrying_both_spellings_loads_with_canonical_winning() {
    // The layer path is the one that matters: canonicalize the value the
    // way `load` does, then deserialize the result.
    let (v, renames) = canonicalize_aliases(
        parse(&layer("timeout_ms    = 60000", "timeout_ms    = 300000")),
        Path::new("x.toml"),
    );
    assert_eq!(renames.len(), 1);
    let cfg: Config = v.try_into().unwrap();
    // The canonical spelling ([tools.bash]) wins the conflict; the legacy
    // table only fills keys the canonical one does not set.
    assert_eq!(cfg.tools.bash.timeout_ms, 60_000);
    // The legacy table's keys fill where the canonical one is absent:
    let (v, _) = canonicalize_aliases(
        parse(&layer("timeout_ms    = 60000", "max_output_kb = 512")),
        Path::new("x.toml"),
    );
    let fills: Config = v.try_into().unwrap();
    assert_eq!(fills.tools.bash.timeout_ms, 60_000);
    assert_eq!(fills.tools.bash.max_output_kb, 512);
}

#[test]
fn the_sibling_alias_pair_loads_in_both_orders() {
    let both = |base: &str, over: &str| -> String {
        let dir = tempfile::tempdir().unwrap();
        let (b, o) = (
            dir.path().join("base.toml"),
            dir.path().join("overlay.toml"),
        );
        std::fs::write(&b, base).unwrap();
        std::fs::write(&o, over).unwrap();
        load(&ConfigSource {
            layers: vec![b, o],
            from_explicit: true,
            absent_base: false,
        })
        .unwrap()
        .permissions
        .default_mode
        .clone()
        .unwrap()
    };
    assert_eq!(
        both(
            "[provider]\nkind = \"claude\"\n[permissions]\ndefaultMode = \"deny\"\n",
            "[provider]\nkind = \"claude\"\n[permissions]\ndefault_mode = \"allow\"\n"
        ),
        "allow"
    );
    assert_eq!(
        both(
            "[provider]\nkind = \"claude\"\n[permissions]\ndefault_mode = \"allow\"\n",
            "[provider]\nkind = \"claude\"\n[permissions]\ndefaultMode = \"deny\"\n"
        ),
        "deny"
    );
    assert_eq!(
        both(
            "[provider]\nkind = \"claude\"\n[permissions]\ndefaultMode = \"deny\"\n",
            "[provider]\nkind = \"claude\"\n[permissions]\ndefault_mode = \"ask\"\n"
        ),
        "ask"
    );
}

#[test]
fn the_controls_load_exactly_as_before() {
    // Alias-only:
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.toml");
    let over = dir.path().join("overlay.toml");
    std::fs::write(&base, layer("", "timeout_ms    = 60000")).unwrap();
    let cfg = load(&ConfigSource {
        layers: vec![base.clone()],
        from_explicit: true,
        absent_base: false,
    })
    .unwrap();
    assert_eq!(cfg.tools.bash.timeout_ms, 60_000);
    // Same spelling in both layers — the overlay wins (today's rule):
    std::fs::write(&over, layer("timeout_ms    = 300000", "")).unwrap();
    let cfg = load(&ConfigSource {
        layers: vec![base, over],
        from_explicit: true,
        absent_base: false,
    })
    .unwrap();
    assert_eq!(cfg.tools.bash.timeout_ms, 300_000);
}

#[test]
fn renames_are_reported_naming_the_file_and_the_pair() {
    let dir = tempfile::tempdir().unwrap();
    let over = dir.path().join("overlay.toml");
    std::fs::write(&over, layer("", "timeout_ms    = 60000")).unwrap();
    let value: toml::Value = toml::from_str(&std::fs::read_to_string(&over).unwrap()).unwrap();
    let (_, renames) = canonicalize_aliases(value, &over);
    assert_eq!(renames.len(), 1);
    let r = &renames[0];
    assert!(r.contains("[tools.shell] → [tools.bash]"), "{r}");
    assert!(r.contains(over.to_str().unwrap()), "{r}");
}

#[test]
fn a_still_broken_merged_configuration_names_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.toml");
    let over = dir.path().join("overlay.toml");
    std::fs::write(&base, PROVIDER).unwrap();
    std::fs::write(&over, PROVIDER).unwrap(); // provider twice: no conflict
                                              // A genuine type error the normalization does not touch:
    std::fs::write(
        &over,
        "[provider]\nkind = \"claude\"\n\n[ui]\nmouse_scroll = \"not-a-bool\"\n",
    )
    .unwrap();
    let err = load(&ConfigSource {
        layers: vec![base, over],
        from_explicit: true,
        absent_base: false,
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains("merged configuration ("), "{err}");
    assert!(err.contains("base.toml"), "{err}");
    assert!(err.contains("overlay.toml"), "{err}");
}

// --- example/config.example.toml ---------------------------------------------

const EXAMPLE: &str = include_str!("../../example/config.example.toml");

/// The setting on a line that is switched off, i.e. the line without its `#`.
/// The file writes text as `# text` and settings as `#key = value`; the items of
/// a list that is switched off stand after `#` and two spaces.
fn switched_off(line: &str) -> Option<String> {
    let rest = line.trim_start().strip_prefix('#')?;
    let setting = match rest.chars().next()? {
        ' ' => rest.starts_with("  \""),
        c => c != '#',
    };
    setting.then(|| rest.to_string())
}

fn is_header(setting: &str) -> bool {
    let name = setting.split('#').next().unwrap_or_default().trim();
    name.starts_with('[') && name.ends_with(']')
}

/// The key that a line sets, if it does.
fn key_of(setting: &str) -> Option<String> {
    let (key, _) = setting.split_once('=')?;
    let key = key.trim();
    let bare = |c: char| c.is_ascii_alphanumeric() || c == '_';
    (!key.is_empty() && key.chars().all(bare)).then(|| key.to_string())
}

/// Settings of the example that are switched off and belong together.
struct Block {
    /// The header of their section.
    header: String,
    lines: Vec<usize>,
    /// The active lines whose keys they set again, and so take the place of.
    /// Only the block of an alternative has any.
    replaces: Vec<usize>,
}

/// The switched-off settings, as one block for each section, and one more for each
/// alternative to what is active there. An alternative begins with a key that
/// stands in the section already.
fn example_blocks(text: &str) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut header = String::new();
    let mut active: Vec<(String, usize)> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut fresh = true;
    for (n, line) in text.lines().enumerate() {
        let off = switched_off(line);
        let setting = off.as_deref().unwrap_or(line);
        if is_header(setting) {
            header = setting.trim().to_string();
            active.clear();
            fresh = true;
        }
        let key = key_of(setting);
        if off.is_none() {
            active.extend(key.map(|key| (key, n)));
            continue;
        }
        let replaced = active
            .iter()
            .find(|(k, _)| Some(k) == key.as_ref())
            .map(|(_, line)| *line);
        let again = key.as_ref().is_some_and(|key| keys.contains(key))
            || replaced.is_some() && blocks.last().is_some_and(|b| b.replaces.is_empty());
        if fresh || again {
            keys.clear();
            blocks.push(Block {
                header: header.clone(),
                lines: Vec::new(),
                replaces: Vec::new(),
            });
            fresh = false;
        }
        let block = blocks.last_mut().unwrap();
        block.lines.push(n);
        block.replaces.extend(replaced);
        keys.extend(key);
    }
    blocks
}

/// `text` with the settings of `blocks` switched on, and without those whose place
/// they take.
fn switch_on(text: &str, blocks: &[&Block]) -> String {
    let mut out = String::new();
    for (n, line) in text.lines().enumerate() {
        match switched_off(line) {
            Some(setting) if blocks.iter().any(|b| b.lines.contains(&n)) => out.push_str(&setting),
            _ if blocks.iter().any(|b| b.replaces.contains(&n)) => {}
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

/// Every case the example describes: as shipped, each block on its own, and all
/// blocks together, once for each of the two alternatives of opencode.
fn example_cases(text: &str) -> Vec<(String, String)> {
    let blocks = example_blocks(text);
    let mut cases = vec![("as shipped".to_string(), text.to_string())];
    for block in &blocks {
        cases.push((
            format!("{} at line {}", block.header, block.lines[0] + 1),
            switch_on(text, &[block]),
        ));
    }
    let (alternatives, mut together): (Vec<&Block>, Vec<&Block>) =
        blocks.iter().partition(|b| !b.replaces.is_empty());
    let headers: Vec<&str> = alternatives.iter().map(|b| b.header.as_str()).collect();
    assert_eq!(headers, ["[provider.opencode]"; 2], "local mode and Zen");
    for alternative in alternatives {
        together.push(alternative);
        cases.push((
            format!("all with that of line {}", alternative.lines[0] + 1),
            switch_on(text, &together),
        ));
        together.pop();
    }
    cases
}

/// What of `written` did not arrive in `loaded`, the configuration written out
/// again. serde drops a key it does not know without a word, so such a key is
/// missing there; the same goes for an older spelling, which comes back under
/// its present name.
fn lost(written: &toml::Value, loaded: Option<&toml::Value>, path: &str, out: &mut Vec<String>) {
    use toml::Value;
    match (written, loaded) {
        (Value::Table(w), Some(Value::Table(l))) => {
            for (key, value) in w {
                lost(value, l.get(key), &format!("{path}.{key}"), out);
            }
        }
        (Value::Array(w), Some(Value::Array(l))) if w.len() == l.len() => {
            for (i, (value, other)) in w.iter().zip(l).enumerate() {
                lost(value, Some(other), &format!("{path}[{i}]"), out);
            }
        }
        // f32 fields come back with the digits of an f64.
        (Value::Float(w), Some(Value::Float(l))) if (w - l).abs() < 1e-6 => {}
        (w, Some(l)) if w == l => {}
        _ => out.push(path.to_string()),
    }
}

/// Load `text` the way agent-cli does and have each part of it checked by the
/// code that uses it.
fn check_example(text: &str) -> std::result::Result<Config, String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, text).unwrap();
    let source = ConfigSource {
        layers: vec![path],
        from_explicit: true,
        absent_base: false,
    };
    let cfg = load(&source).map_err(|e| e.to_string())?;

    let written: toml::Value = toml::from_str(text).unwrap();
    let loaded = toml::Value::try_from(&cfg).unwrap();
    let mut ignored = Vec::new();
    lost(&written, Some(&loaded), "", &mut ignored);
    // An unknown [provider.x] is kept, but nothing reads it — with one
    // exception: a section that names its wire in `api` is a provider of the
    // user's own, and whoever asked for its name reads it from `configured`.
    ignored.extend(cfg.provider.extras.keys().map(|k| format!(".provider.{k}")));
    ignored.retain(|k| {
        !cfg.provider
            .configured
            .contains_key(k.trim_start_matches(".provider."))
    });
    if !ignored.is_empty() {
        return Err(format!("ignored: {}", ignored.join(", ")));
    }

    let warnings = crate::permissions::Ruleset::from_config(&cfg.permissions)
        .warnings()
        .to_vec();
    if !warnings.is_empty() {
        return Err(warnings.join("; "));
    }
    let tools = crate::tools::ToolRegistry::build(&cfg, None, None).names();
    if tools.len() != cfg.tools.enabled.len() {
        return Err(format!("[tools] enabled: only {tools:?} exist"));
    }

    // Building a backend checks its settings and starts nothing. A program and a
    // key have to be there, so this test binary and PATH stand in for them.
    for kind in crate::ai::SUPPORTED {
        let entry = cfg.provider_entry(kind);
        if entry.is_none() && *kind != "opencode-go" {
            continue;
        }
        for at_prompt in [true, false] {
            let mut cfg = cfg.clone();
            cfg.provider.kind = kind.to_string();
            cfg.start.at_prompt = at_prompt;
            if let Some(entry) = cfg.provider_entry_mut(kind) {
                if kind.ends_with("-cli") {
                    let program = std::env::current_exe().unwrap();
                    entry.bin = Some(program.display().to_string());
                }
                if entry.api_key_env.is_some() {
                    entry.api_key_env = Some("PATH".to_string());
                }
            }
            crate::ai::build(&mut cfg, &source).map_err(|e| format!("{kind}: {e}"))?;
        }
    }
    Ok(cfg)
}

/// What a request of an HTTP backend depends on, from the section `entry`.
fn http_backend(kind: &str, entry: ProviderEntry) -> String {
    let mut cfg: Config = toml::from_str(&format!("[provider]\nkind = \"{kind}\"\n")).unwrap();
    *cfg.provider_entry_mut(kind).unwrap() = entry;
    // As `ai::build` does.
    cfg.apply_opencode_go_defaults();
    cfg.apply_codex_wire_defaults();
    let source = ConfigSource::default();
    match kind {
        "strata" => {
            let p = crate::ai::codex::CodexProvider::from_config(&cfg, &source).unwrap();
            format!(
                "{} {} {:?} {:?}",
                p.base_url, p.model, p.api_key, p.temperature
            )
        }
        "ollama" => {
            let p = crate::ai::ollama::OllamaProvider::from_config(&cfg, &source).unwrap();
            format!(
                "{} {} {} {:?}",
                p.base_url, p.model, p.max_retries, p.temperature
            )
        }
        "llama.cpp" => {
            // All it adds to a request is optional and read from the section:
            // built by the configured construction now, under the name of the
            // kind. What the request holds is the section's own keys, so the
            // shape of the entry stands for it as before; the default address
            // is resolved by the kind's rule (`/v1` behind a pathless one).
            let provider = crate::ai::build(&mut cfg, &source).unwrap();
            let mut entry = cfg.provider.llamacpp.unwrap();
            entry.model = None;
            entry.base_url = None;
            format!(
                "{} {} {:?} {:?}",
                provider.name(),
                provider.model(),
                provider.client_debug().contains("900s"),
                entry.temperature
            )
        }
        _ => {
            let p = crate::ai::opencode::OpenCodeProvider::from_config(&cfg, &source).unwrap();
            format!(
                "{} {} {:?} {:?} {:?} {} {}",
                p.base_url,
                p.model,
                p.api_key,
                p.cloud_api,
                p.temperature,
                p.max_tokens,
                p.persistent_session
            )
        }
    }
}

/// The first case of the example that is refused.
fn check_all_cases(text: &str) -> std::result::Result<(), String> {
    for (name, case) in example_cases(text) {
        check_example(&case).map_err(|e| format!("{name}: {e}"))?;
    }
    Ok(())
}

#[test]
fn example_config_loads_as_shipped_with_defaults_but_for_the_samples() {
    let shipped = check_example(EXAMPLE).unwrap();
    let mut bare: Config = toml::from_str("[provider]\nkind = \"claude-cli\"\n").unwrap();
    let on = |kind: &&str| shipped.provider_entry(kind).is_some();
    let kinds: Vec<&str> = crate::ai::SUPPORTED.iter().copied().filter(on).collect();
    assert_eq!(
        kinds,
        [
            "claude",
            "claude-cli",
            "codex-cli",
            "ollama",
            "opencode",
            "opencode-go",
            "strata",
            "maya",
            "coralbricks",
            "llama.cpp"
        ]
    );
    // The model of this one is marked as a sample. That the others act like empty
    // sections is tested below, and for the two programs with their settings.
    let claude = shipped.provider.claude.clone().unwrap();
    assert_eq!(
        claude.base_url.as_deref(),
        Some("https://api.anthropic.com")
    );
    assert_eq!(claude.api_key_env.as_deref(), Some("ANTHROPIC_API_KEY"));
    assert_eq!(claude.thinking, Some(true));
    bare.provider = shipped.provider.clone();
    bare.provider.kind = "claude-cli".to_string();
    // Two more samples: calls run without a question, and `spawn` is offered.
    bare.runtime.auto_approve_tools = true;
    bare.tools.enabled.push("spawn".to_string());
    assert_eq!(
        toml::Value::try_from(&shipped).unwrap(),
        toml::Value::try_from(&bare).unwrap()
    );
}

#[test]
fn example_config_sections_of_http_backends_act_like_empty_ones() {
    for kind in ["strata", "ollama", "llama.cpp"] {
        let (example, empty) = tests_example_entry(kind, "");
        assert_eq!(http_backend(kind, example), http_backend(kind, empty));
    }
    // Compared without building them: that depends on the variable of the key.
    for kind in ["strata", "maya", "coralbricks"] {
        let (example, empty) = tests_example_entry(kind, "");
        let filled = |entry: ProviderEntry| {
            let mut cfg = selecting(kind, "");
            *cfg.provider_entry_mut(kind).unwrap() = entry;
            toml::Value::try_from(cfg.codex_wire_entry(kind).unwrap().1).unwrap()
        };
        assert_eq!(filled(example), filled(empty), "{kind}");
    }
    let (example, empty) = tests_example_entry("opencode", "");
    let resolved = |entry: ProviderEntry| {
        let mut cfg: Config = toml::from_str("[provider]\nkind = \"opencode-go\"\n").unwrap();
        cfg.provider.opencode = Some(entry);
        cfg.apply_opencode_go_defaults();
        toml::Value::try_from(&cfg).unwrap()
    };
    assert_eq!(resolved(example), resolved(empty));
}

/// The section and its alternatives with a key and without one, as the example
/// says. PATH stands in for a variable that is set.
#[test]
fn example_config_opencode_does_what_its_comments_say() {
    let with_key = |entry: &ProviderEntry, set: bool| {
        let name = if set { "PATH" } else { "AGENT_CLI_TEST_UNSET" };
        ProviderEntry {
            api_key_env: Some(name.to_string()),
            ..entry.clone()
        }
    };
    let (shipped, empty) = tests_example_entry("opencode", "");
    let key = format!("{:?}", std::env::var("PATH").ok());

    // Both kinds do the same: Go with the key, and without it local mode at Go.
    for set in [true, false] {
        let entry = with_key(&shipped, set);
        let go = http_backend("opencode-go", entry.clone());
        assert_eq!(http_backend("opencode", entry), go);
        assert!(go.starts_with("https://opencode.ai/zen/go/v1 qwen3.8-max "));
        assert_eq!(go.contains(&key), set, "{go}");
        assert_eq!(go.contains("None OpenAi"), !set, "{go}");
    }

    // The alternatives are the defaults of kind = "opencode" in its two modes.
    let blocks = example_blocks(EXAMPLE);
    let entries: Vec<ProviderEntry> = blocks
        .iter()
        .filter(|b| !b.replaces.is_empty())
        .map(|b| {
            let cfg: Config = toml::from_str(&switch_on(EXAMPLE, &[b])).unwrap();
            cfg.provider.opencode.unwrap()
        })
        .collect();
    let [local, zen] = &entries[..] else {
        panic!("{entries:?}");
    };
    assert_eq!(local.persistent_session, Some(true));
    let local = ProviderEntry {
        api_key_env: None,
        persistent_session: None,
        ..local.clone()
    };
    let backend = http_backend("opencode", local);
    assert!(backend.starts_with("http://127.0.0.1:4096 "), "{backend}");
    assert_eq!(backend, http_backend("opencode", empty.clone()));
    let backend = http_backend("opencode", with_key(zen, true));
    assert!(
        backend.starts_with("https://opencode.ai/zen/v1 "),
        "{backend}"
    );
    assert_eq!(backend, http_backend("opencode", with_key(&empty, true)));
}

#[test]
fn example_config_loads_with_each_block_switched_on() {
    let headers: Vec<String> = example_blocks(EXAMPLE)
        .into_iter()
        .map(|b| b.header)
        .collect();
    for section in [
        "[provider.claude]",
        "[provider.claude-cli]",
        "[provider.codex-cli]",
        "[provider.codex]",
        "[provider.opencode]",
        "[provider.\"llama.cpp\"]",
        "[runtime]",
        "[tools.websearch]",
        "[permissions]",
        "[mcp]",
        "[[mcp.servers]]",
    ] {
        assert!(headers.iter().any(|h| h == section), "{section} is missing");
    }
    check_all_cases(EXAMPLE).unwrap();
}

/// A setting written like text (`# key = value`) would be tested by nobody.
#[test]
fn example_config_writes_settings_and_text_differently() {
    for (n, line) in EXAMPLE.lines().enumerate() {
        if let Some(text) = line.trim_start().strip_prefix("# ") {
            let setting = toml::from_str::<toml::Table>(text).is_ok_and(|t| !t.is_empty());
            assert!(!setting, "line {}: {line}", n + 1);
        }
    }
}

/// Each key of the configuration is in the example, active or switched off.
#[test]
fn example_config_shows_every_key() {
    fn keys(value: &serde_json::Value) -> Vec<String> {
        value.as_object().unwrap().keys().cloned().collect()
    }
    let cases = example_cases(EXAMPLE);
    let mut entries = std::collections::BTreeSet::new();
    let mut missing = Vec::new();
    // The two cases with everything switched on differ in opencode only.
    for (_, text) in &cases[cases.len() - 2..] {
        let written: toml::Value = toml::from_str(text).unwrap();
        for (_, entry) in written["provider"].as_table().unwrap() {
            if let Some(entry) = entry.as_table() {
                entries.extend(entry.keys().cloned());
            }
        }
        let servers = written["mcp"]["servers"].as_array().unwrap();
        for key in keys(&serde_json::to_value(McpServerConfig::default()).unwrap()) {
            if !servers.iter().any(|s| s.get(&key).is_some()) {
                missing.push(format!("mcp.servers.{key}"));
            }
        }
        let cfg: Config = toml::from_str(text).unwrap();
        let all = serde_json::to_value(&cfg).unwrap();
        for section in keys(&all) {
            for key in keys(&all[&section]) {
                let Some(shown) = written.get(&section).and_then(|s| s.get(&key)) else {
                    missing.push(format!("{section}.{key}"));
                    continue;
                };
                if section == "tools" && all[&section][&key].is_object() {
                    for inner in keys(&all[&section][&key]) {
                        if shown.get(&inner).is_none() {
                            missing.push(format!("{section}.{key}.{inner}"));
                        }
                    }
                }
            }
        }
    }
    for key in keys(&serde_json::to_value(ProviderEntry::default()).unwrap()) {
        if !entries.contains(&key) {
            missing.push(format!("provider.*.{key}"));
        }
    }
    assert!(missing.is_empty(), "not in the example: {missing:?}");
}

/// The checks above find what they are there for.
#[test]
fn example_config_checks_find_mistakes() {
    for (from, to, expected) in [
        // Misspelled: active, switched off, a whole section, a backend.
        (
            "\nthinking    = ",
            "\nthinkin     = ",
            "provider.claude.thinkin",
        ),
        (
            "#prompt_cache ",
            "#prompt_cash ",
            "provider.claude.prompt_cash",
        ),
        ("[history]", "[histroy]", "histroy"),
        (
            "\n[provider.ollama]",
            "\n[provider.olama]",
            "provider.olama",
        ),
        ("#[provider.codex]", "#[provider.codx]", "provider.codx"),
        // The wrong type, active and switched off.
        ("= 2000 ", "= \"2000\" ", "invalid type"),
        (
            "\nmax_retries = 3 ",
            "\nmax_retries = \"3\" ",
            "invalid type",
        ),
        ("#top_k          = 80", "#top_k = \"80\"", "invalid type"),
        // In an alternative.
        (
            "#persistent_session = true",
            "#persistent_sesion = true",
            "provider.opencode.persistent_sesion",
        ),
        // Older keys: one that is gone, one that has another name now.
        (
            "\ntimeout_ms    = 120000   ",
            "\ntimeout_secs  = 120   ",
            "timeout_secs",
        ),
        ("[tools.bash]", "[tools.shell]", "tools.shell"),
        // Values the backends, the rules and the tools do not know.
        (
            "\nmode               = \"delegation\"",
            "\nmode = \"delegate\"",
            "claude-cli",
        ),
        (
            "#transport           = \"app-server\"",
            "#transport = \"oneshot\"",
            "codex-cli",
        ),
        (
            "#default_mode = \"ask\"",
            "#default_mode = \"asks\"",
            "default_mode",
        ),
        ("\"spawn\"", "\"spawm\"", "[tools] enabled"),
    ] {
        assert_eq!(EXAMPLE.matches(from).count(), 1, "{from:?} in the example");
        let error = check_all_cases(&EXAMPLE.replace(from, to)).expect_err(to);
        assert!(error.contains(expected), "{to:?}: {error}");
    }
}

#[test]
fn a_missing_explicit_config_is_an_error_beside_an_existing_one() {
    let dir = tempfile::tempdir().unwrap();
    let present = dir.path().join("a.toml");
    let missing = dir.path().join("missing.toml");
    std::fs::write(&present, "[provider]\nkind = \"ollama\"\n").unwrap();
    for named in [[&present, &missing], [&missing, &present]] {
        let source = resolve_path(&named.map(PathBuf::clone)).unwrap();
        let err = load(&source).unwrap_err().to_string();
        assert!(err.contains("missing.toml"), "{err}");
    }
}

#[test]
fn nothing_is_reported_as_renamed_where_nothing_was() {
    let bash = "timeout_ms = 60000";
    let (value, renames) = canonicalize_aliases(parse(&layer(bash, "")), Path::new("x.toml"));
    assert_eq!(renames, [] as [String; 0]);
    let cfg: Config = value.try_into().unwrap();
    assert_eq!(cfg.tools.bash.timeout_ms, 60_000);
}

#[test]
fn the_generated_config_says_what_is_true() {
    // Every key of the two sections is there, with its default.
    let ui = toml::Value::try_from(UiConfig::default()).unwrap();
    let spawn = toml::Value::try_from(SpawnConfig::default()).unwrap();
    let written = parse(DEFAULT_CONFIG);
    assert_eq!(written["ui"], ui);
    assert_eq!(written["spawn"], spawn);
    for stale in [
        "`peer` for send_to/stop_agent",
        "stdio transport (and MCP tools) are supported",
        "applied to the codex entry",
    ] {
        assert!(!DEFAULT_CONFIG.contains(stale), "{stale}");
    }
    assert!(DEFAULT_CONFIG.contains("`agent` for stop_agent"));
}

/// The block the generated file and the example hold switched off, as the
/// example describes the provider of the user's own: switched on, it loads as
/// one and answers for its name.
#[test]
fn each_file_shows_a_provider_of_the_users_own_switched_off() {
    for (name, text) in [
        ("the generated file", DEFAULT_CONFIG),
        ("the example", EXAMPLE),
    ] {
        // The example writes `#key = value`; the generated file writes the
        // block in the columns of its own keys, one blank into the comment.
        let marked = |pad: char| format!("#base_url{pad}   = \"https://example.invalid/v1\"");
        let n = text.matches(&marked(' ')[..]).count() + text.matches(&marked('#')[..]).count();
        assert_eq!(n, 1, "{name} holds the block once");
        let blocks = example_blocks(text);
        let block = blocks
            .iter()
            .find(|b| b.header == "[provider.example]")
            .unwrap_or_else(|| panic!("{name} has no example block"));
        let cfg =
            check_example(&switch_on(text, &[block])).unwrap_or_else(|e| panic!("{name}: {e}"));
        let configured = match cfg.resolve_kind("example") {
            Some(ResolvedKind::Configured(configured)) => configured,
            other => panic!("{name}: {other:?}"),
        };
        assert_eq!(configured.name, "example");
        assert_eq!(configured.model, "some-model");
        // The address of the documentation, which resolves to nothing: the
        // sample block must not name a host a copy could reach by accident.
        assert_eq!(configured.base_url, "https://example.invalid/v1");
        assert_eq!(configured.wire, Wire::OpenAi, "{name}");
        assert_eq!(configured.api_key_env.as_deref(), Some("EXAMPLE_API_KEY"));
    }
}

#[test]
fn each_file_loads_as_shipped_with_claude_cli_selected() {
    for (name, text) in [
        ("the generated file", DEFAULT_CONFIG),
        ("the example", EXAMPLE),
    ] {
        let cfg = check_example(text).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(cfg.provider.kind, "claude-cli", "{name}");
        assert!(matches!(
            cfg.resolve_kind("claude-cli"),
            Some(ResolvedKind::Known("claude-cli"))
        ));
        // The block of the provider of the user's own is off, so the name
        // answers for nothing: no section, no provider, and the error that
        // says today what a section of one's own would be.
        assert!(cfg.resolve_kind("example").is_none(), "{name}");
        assert!(cfg.provider_entry("example").is_none(), "{name}");
        let err = cfg
            .try_resolve_kind("example")
            .expect_err("the block is off");
        assert!(
            err.to_string().contains("unknown provider kind"),
            "{name}: {err}"
        );
    }
}

#[test]
fn the_sample_block_of_the_users_own_names_no_real_host() {
    // The commented `[provider.example]` block is the form a copy would carry
    // into a file of its own: its base_url is the documentation's
    // never-resolving address, not a host a mislaid key could reach.
    for (name, text) in [
        ("the generated file", DEFAULT_CONFIG),
        ("the example", EXAMPLE),
    ] {
        let blocks = example_blocks(text);
        let block = blocks
            .iter()
            .find(|b| b.header == "[provider.example]")
            .unwrap_or_else(|| panic!("{name} has no example block"));
        let body: String = block
            .lines
            .iter()
            .filter_map(|n| text.lines().nth(*n))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !body.contains("opencode.ai"),
            "{name}: the sample block names a real host: {body}"
        );
        assert!(
            body.contains("https://example.invalid/v1"),
            "{name}: the sample block does not name the documentation's address: {body}"
        );
    }
}

// ── D30: the four kinds built by the configured construction ─────────────

/// `kind = "<kind>"` alone, a section with the `api` of the kind, an empty
/// section and one that repeats the defaults: every shape builds a provider
/// that answers as the kind has always answered, and `config show` writes the
/// configuration it loaded as before.
#[test]
fn the_four_kinds_build_the_same_whatever_the_section_says() {
    // CoralBricks' variable may be set for the process the tests run in where
    // the key would be read and the provider built; the build refuses without
    // one, so this test sets a value of its own.
    std::env::set_var("CORALBRICKS_API_KEY", "d30-key");
    let kind_of = |kind: &str, section: &str| -> Box<dyn crate::ai::Provider> {
        let mut cfg: Config =
            toml::from_str(&format!("[provider]\nkind = \"{kind}\"\n{section}")).unwrap();
        let before = toml::Value::try_from(&cfg).unwrap();
        let p = crate::ai::build(&mut cfg, &ConfigSource::default())
            .unwrap_or_else(|e| panic!("{kind} with {section:?}: {e}"));
        // The kind stays what it was: `config show` writes the file back
        // as it stands.
        let after = toml::Value::try_from(&cfg).unwrap();
        assert_eq!(
            after["provider"]["kind"], before["provider"]["kind"],
            "{kind}"
        );
        p
    };
    for kind in ["strata", "maya", "coralbricks", "llama.cpp"] {
        for section in [
            String::new(),
            format!("[provider.{kind}]\n"),
            format!("[provider.{kind}]\napi = \"openai\"\n"),
            format!("[provider.\"{kind}\"]\n\n"),
        ] {
            let p = kind_of(kind, &section);
            assert_eq!(p.name(), kind, "{kind} with {section:?}");
        }
    }
    std::env::remove_var("CORALBRICKS_API_KEY");
}

/// Every key the table names for a kind, laid over the section: the four
/// resolve to the shape of the table wherever the section leaves a key unset,
/// and a written key wins.
#[test]
fn the_table_fills_exactly_what_the_section_leaves_unset() {
    let cases = [
        ("strata", "strata", "http://127.0.0.1:8080/v1", None),
        ("maya", "maya", "http://127.0.0.1:8080/v1", None),
        (
            "coralbricks",
            "coralbricks/glm-5.4-value",
            "https://inference.coralbricks.ai/v1",
            Some("CORALBRICKS_API_KEY"),
        ),
        ("llama.cpp", "default", "http://127.0.0.1:8080/v1", None),
    ];
    for (kind, model, base_url, key) in cases {
        for section in [String::new(), format!("[provider.{kind}]\n")] {
            let cfg: Config =
                toml::from_str(&format!("[provider]\nkind = \"{kind}\"\n{section}")).unwrap();
            let resolved = match cfg.resolve_kind(kind) {
                Some(ResolvedKind::Configured(resolved)) => resolved,
                other => panic!("{kind} with {section:?}: {other:?}"),
            };
            assert_eq!(resolved.model, model, "{kind} with {section:?}");
            assert_eq!(resolved.base_url, base_url, "{kind} with {section:?}");
            assert_eq!(resolved.wire, Wire::OpenAi, "{kind} with {section:?}");
            assert_eq!(resolved.name, kind, "{kind} with {section:?}");
            assert_eq!(
                resolved.api_key_env.as_deref(),
                key,
                "{kind} with {section:?}"
            );
            // The sampling keys are unset where the section has none.
            for unset in ["max_tokens", "top_k", "top_p", "seed"] {
                let none = match unset {
                    "top_k" | "top_p" => resolved.top_k.is_none() && resolved.top_p.is_none(),
                    "seed" => resolved.seed.is_none(),
                    _ => resolved.max_tokens.is_none(),
                };
                assert!(none, "{kind} with {section:?}: {unset} is unset");
            }
        }
    }
}
