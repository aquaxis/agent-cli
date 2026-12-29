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

#[cfg(test)]
#[path = "../../tests/unit/tools.rs"]
pub(crate) mod tests;
