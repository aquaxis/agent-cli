use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::Result;
use crate::ipc::registry;
use crate::tools::{Tool, ToolCtx, ToolOutput};

/// LLM-callable tool that lists the agents this agent created. Read-only: it is
/// one registry scan, and dead peers are already gone because the registry
/// prunes them as it reads. It shows only this agent's own tree — peers created
/// by someone else are not this agent's to manage.
pub struct ListAgentsTool;

#[derive(Debug, Deserialize)]
struct ListArgs {
    /// `"children"` for direct children only, `"subtree"` (the default) for
    /// everything below this agent.
    #[serde(default)]
    scope: Option<String>,
}

#[async_trait]
impl Tool for ListAgentsTool {
    fn name(&self) -> &str {
        "list_agents"
    }

    fn description(&self) -> &str {
        "List the agents you created and are responsible for: id, name, provider/model, group and depth, and whether each is a direct child or a deeper descendant. Use scope=children for your direct children only. Reach one with send_to, stop one with stop_agent."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "scope": {
                    "type": "string",
                    "enum": ["children", "subtree"],
                    "description": "children = your direct children only; subtree (default) = every agent below you."
                }
            }
        })
    }

    async fn invoke(&self, args: Value, ctx: &ToolCtx) -> Result<ToolOutput> {
        let parsed: ListArgs = serde_json::from_value(args)?;
        let children_only = matches!(parsed.scope.as_deref(), Some("children"));

        let rows = match registry::descendants_of(&ctx.registry_dir, &ctx.self_id) {
            Ok(r) => r,
            Err(e) => return Ok(ToolOutput::err(format!("could not read the registry: {e}"))),
        };
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|(_, distance)| !children_only || *distance == 1)
            .collect();

        if rows.is_empty() {
            // Nothing to manage is an answer, not a failure.
            return Ok(ToolOutput::ok(if children_only {
                "no child agents".to_string()
            } else {
                "no agents below this one".to_string()
            }));
        }

        // Names of everything live, so a descendant can be described by the
        // agent that owns it rather than by a bare id.
        let live: Vec<_> = registry::list_entries(&ctx.registry_dir).unwrap_or_default();
        let label_of = |id: &crate::id::AgentId| -> String {
            live.iter()
                .find(|e| e.id.as_str() == id.as_str())
                .and_then(|e| e.name.clone())
                .unwrap_or_else(|| id.to_string())
        };

        let mut out = String::new();
        for (entry, distance) in &rows {
            let relation = if *distance == 1 {
                "child".to_string()
            } else {
                match entry.parent() {
                    // The agent in between may have exited; its child keeps
                    // running and is still this agent's to stop.
                    Some(parent) if !live.iter().any(|e| e.id.as_str() == parent.as_str()) => {
                        format!("descendant (via {}, no longer running)", label_of(parent))
                    }
                    Some(parent) => format!("descendant (via {})", label_of(parent)),
                    None => "descendant".to_string(),
                }
            };
            out.push_str(&format!(
                "{}  name={}  provider={} model={}  group={}  depth={}  {}\n",
                entry.id,
                entry.name.as_deref().unwrap_or("-"),
                entry.provider,
                entry.model,
                entry
                    .group
                    .as_ref()
                    .map(|g| g.to_string())
                    .unwrap_or_else(|| "-".into()),
                entry.depth(),
                relation
            ));
        }
        Ok(ToolOutput::ok(out.trim_end().to_string()))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tools/list_agents/tests_support.rs"]
pub(crate) mod tests_support;

#[cfg(test)]
#[path = "../../tests/unit/tools/list_agents.rs"]
mod tests;
