use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::commands::{self, Stop};
use crate::error::Result;
use crate::ipc::registry;
use crate::tools::{Tool, ToolCtx, ToolOutput};

/// LLM-callable tool that stops an agent this agent created.
///
/// It may only reach the caller's **own subtree**: a sibling, the agent that
/// created the caller, the caller itself, and any unrelated peer are refused.
/// That is what makes stopping safe to offer by default — an agent can undo
/// what it did and nothing more. A person keeps the unrestricted
/// `agent-cli stop` and the REPL's `/stop`.
pub struct StopAgentTool;

#[derive(Debug, Deserialize)]
struct StopArgs {
    /// Agent id or display name.
    agent: String,
}

#[async_trait]
impl Tool for StopAgentTool {
    fn name(&self) -> &str {
        "stop_agent"
    }

    fn description(&self) -> &str {
        "Stop an agent you created, by id or name, shutting it down gracefully. You can only stop agents in your own tree (the ones you spawned, and the ones they spawned); anything else is refused. Use list_agents to see what you can stop."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "agent": {"type": "string", "description": "Agent id or display name, as shown by list_agents."}
            },
            "required": ["agent"]
        })
    }

    async fn invoke(&self, args: Value, ctx: &ToolCtx) -> Result<ToolOutput> {
        let parsed: StopArgs = serde_json::from_value(args)?;
        let key = parsed.agent.trim();

        let target = match registry::resolve_peer(&ctx.registry_dir, key) {
            Ok(t) => t,
            Err(_) => {
                return Ok(ToolOutput::err(format!(
                "no running agent matches {key:?}. Use list_agents to see the agents you can stop."
            )))
            }
        };

        if let Err(why) = stop_permission(&target, &ctx.self_id, &ctx.ancestors, key) {
            return Ok(ToolOutput::err(why));
        }

        let agent = format!(
            "{} (name={})",
            target.id,
            target.name.as_deref().unwrap_or("-")
        );
        match commands::request_stop(&ctx.registry_dir, key).await {
            Ok((_, outcome)) => Ok(ToolOutput::ok(match outcome {
                Stop::Done => format!("stopped {agent}"),
                Stop::Draining => {
                    format!("asked {agent} to stop; it is still finishing and then ends by itself")
                }
                Stop::Signalled => {
                    format!("could not reach {agent}, sent it SIGTERM; its end is not confirmed")
                }
            })),
            Err(e) => Ok(ToolOutput::err(format!("could not stop {key:?}: {e}"))),
        }
    }
}

/// Whether this agent may stop `target`, and why not when it may not.
///
/// Pure, so the rule that decides what an agent can reach is a table in a test
/// rather than a branch that has to be exercised against real processes. The
/// refusal names the relationship: the model can tell "not mine" from "does not
/// exist" and act accordingly.
fn stop_permission(
    target: &registry::RegistryEntry,
    me: &crate::id::AgentId,
    my_ancestors: &[crate::id::AgentId],
    key: &str,
) -> std::result::Result<(), String> {
    if target.id.as_str() == me.as_str() {
        return Err(
            "that is this agent itself; stopping yourself is not something this tool does."
                .to_string(),
        );
    }
    if target.is_descendant_of(me) {
        return Ok(());
    }
    let relation = if my_ancestors
        .iter()
        .any(|a| a.as_str() == target.id.as_str())
    {
        "it is the agent that created you"
    } else {
        "you did not create it"
    };
    Err(format!(
        "{key:?} is not in your tree: {relation}. You can only stop agents you spawned; \
         list_agents shows them."
    ))
}

#[cfg(test)]
#[path = "../../tests/unit/tools/stop_agent.rs"]
mod tests;
