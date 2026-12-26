use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::agent::AgentEvent;
use crate::ai::ToolSpec;
use crate::config::{Config, ConfigSource};
use crate::error::Result;
use crate::id::AgentId;

pub mod bash;
pub mod edit;
pub mod glob;
pub mod grep;
pub mod list_agents;
pub mod monitor;
pub mod read;
pub mod send_to;
pub mod spawn;
pub mod stop_agent;
pub mod webfetch;
pub mod websearch;
pub mod write;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    pub ok: bool,
    pub content: String,
}

impl ToolOutput {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            ok: true,
            content: text.into(),
        }
    }

    pub fn err(text: impl Into<String>) -> Self {
        Self {
            ok: false,
            content: text.into(),
        }
    }
}

pub struct ToolCtx {
    pub self_id: AgentId,
    /// This agent's group, forwarded to the `spawn` tool so a spawned peer
    /// inherits the same group when the tool call does not override it.
    pub group: Option<crate::id::GroupId>,
    pub registry_dir: PathBuf,
    /// This agent's config source (path), forwarded to the `spawn` tool so a
    /// spawned peer inherits the same config file (hence the same registry_dir).
    pub config_source: ConfigSource,
    /// Optional event channel for tools that stream progress (e.g. `monitor`).
    /// Most tools ignore this field.
    pub event_tx: Option<mpsc::Sender<AgentEvent>>,
    /// The agents that created this one, root first (empty when a human started
    /// it). Its length is this agent's depth, and a peer this agent spawns gets
    /// this chain plus this agent's own id.
    pub ancestors: Vec<crate::id::AgentId>,
    pub spawn_limits: crate::swarm::SpawnLimits,
    /// The `[spawn] exit_when_idle` value this agent's configuration carries
    /// — the default for the peers its `spawn` tool creates, which the tool
    /// call's own `exit_when_idle` argument may override per launch.
    pub spawn_exit_when_idle: bool,
}

/// Abstract tool callable by the AI.
///
/// `name` is the identifier presented to the LLM, `schema` is the JSON Schema for arguments.
/// `invoke` returns a `ToolOutput` from the given arguments and context.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Tool identifier (snake_case recommended).
    fn name(&self) -> &str;
    /// Brief description presented to the LLM.
    fn description(&self) -> &str;
    /// JSON Schema for arguments.
    fn schema(&self) -> Value;
    /// Execute the tool. On failure, return `ToolOutput::err` to the AI.
    async fn invoke(&self, args: Value, ctx: &ToolCtx) -> Result<ToolOutput>;
}

/// The tools an agent has, in the order the model is told of them: that of
/// `[tools] enabled`, then those of the MCP servers. The same configuration gives
/// the same order in every process, which a provider's prompt cache needs.
pub struct ToolRegistry {
    tools: Vec<(String, Arc<dyn Tool>)>,
}

/// Cut `text` to at most `max` bytes, at the end of a character, and say so.
fn cut_output(text: &mut String, max: usize) {
    if text.len() > max {
        text.truncate(text.floor_char_boundary(max));
        text.push_str("\n...[truncated]");
    }
}

/// Map a tool name from config (possibly a pre-rename legacy name) to its
/// current canonical name. `shell` -> `bash`, `fs_read` -> `read`,
/// `fs_write` -> `write`; everything else passes through unchanged.
fn canonical_tool_name(s: &str) -> &str {
    match s {
        "shell" => "bash",
        "fs_read" => "read",
        "fs_write" => "write",
        other => other,
    }
}

impl ToolRegistry {
    pub fn build(cfg: &Config, allowed: Option<&[String]>, denied: Option<&[String]>) -> Self {
        let mut tools: Vec<(String, Arc<dyn Tool>)> = Vec::new();
        let timeout_ms = cfg.tools.bash.timeout_ms;
        let max_kb = cfg.tools.bash.max_output_kb;
        let candidates: Vec<(&str, Arc<dyn Tool>)> = vec![
            ("bash", Arc::new(bash::BashTool::new(timeout_ms, max_kb))),
            ("read", Arc::new(read::ReadTool)),
            ("write", Arc::new(write::WriteTool)),
            ("send_to", Arc::new(send_to::SendToTool)),
            ("spawn", Arc::new(spawn::SpawnTool)),
            ("list_agents", Arc::new(list_agents::ListAgentsTool)),
            ("stop_agent", Arc::new(stop_agent::StopAgentTool)),
            ("monitor", Arc::new(monitor::MonitorTool)),
            ("edit", Arc::new(edit::EditTool)),
            ("glob", Arc::new(glob::GlobTool)),
            ("grep", Arc::new(grep::GrepTool)),
            (
                "websearch",
                Arc::new(websearch::WebSearchTool::new(cfg.clone())),
            ),
            ("webfetch", Arc::new(webfetch::WebFetchTool)),
        ];
        let enabled = &cfg.tools.enabled;
        let place = |name: &str| enabled.iter().position(|t| canonical_tool_name(t) == name);
        for (name, tool) in candidates {
            // Backward compatibility: accept the pre-rename tool names in the
            // `enabled` list (shell -> bash, fs_read -> read, fs_write -> write)
            // so existing config files keep working after the Claude-Code-aligned
            // rename. Without this, old configs would silently lose those tools.
            if place(name).is_none() {
                continue;
            }
            if let Some(allow) = allowed {
                if !allow.iter().any(|t| canonical_tool_name(t) == name) {
                    continue;
                }
            }
            if let Some(deny) = denied {
                if deny.iter().any(|t| canonical_tool_name(t) == name) {
                    continue;
                }
            }
            tools.push((name.to_string(), tool));
        }
        tools.sort_by_key(|(name, _)| place(name));
        ToolRegistry { tools }
    }

    /// Insert externally-discovered tools (e.g. from MCP servers) after the
    /// synchronous `build`. Each tool registers under its own `name()` key,
    /// subject to the same persona allow/deny filter as the built-ins. The
    /// `[tools] enabled` list governs only the built-in candidates, so it does
    /// not gate these.
    pub fn attach(
        &mut self,
        extra: Vec<Arc<dyn Tool>>,
        allowed: Option<&[String]>,
        denied: Option<&[String]>,
    ) {
        for tool in extra {
            let key = tool.name().to_string();
            if let Some(allow) = allowed {
                if !allow.iter().any(|a| a == &key) {
                    continue;
                }
            }
            if let Some(deny) = denied {
                if deny.iter().any(|d| d == &key) {
                    continue;
                }
            }
            match self.tools.iter_mut().find(|(name, _)| *name == key) {
                Some(known) => known.1 = tool,
                None => self.tools.push((key, tool)),
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        let (_, tool) = self.tools.iter().find(|(n, _)| n == name)?;
        Some(tool.clone())
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .iter()
            .map(|(_, t)| ToolSpec {
                name: t.name().to_string(),
                description: t.description().to_string(),
                schema: t.schema(),
            })
            .collect()
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.tools.iter().map(|(name, _)| name.clone()).collect();
        v.sort();
        v
    }
}

/// A `ToolCtx` for tool tests: a fresh agent id, no group or event channel,
/// no ancestors, and the default spawn bounds. Every tool's test module uses
/// this one context so a field added to `ToolCtx` is filled in one place.
#[cfg(test)]
pub(crate) fn test_ctx() -> ToolCtx {
    test_ctx_in(PathBuf::from("/tmp"))
}

/// The same test context, pointed at the registry directory a test's fixture
/// lives in. A tool that resolves peers (`send_to`) needs the directory; every
/// other field keeps the defaults `test_ctx` documents.
#[cfg(test)]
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

#[cfg(test)]
mod tests {
    use super::*;

    fn default_cfg() -> Config {
        toml::from_str(crate::config::tests_default_config()).unwrap()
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
}
