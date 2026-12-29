use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::cli::RunArgs;
use crate::error::Result;
use crate::ipc::{client, IpcMessage};
use crate::tools::{Tool, ToolCtx, ToolOutput};

/// LLM-callable tool that creates a detached agent-cli peer. The new agent runs
/// headless in its own session (it does not depend on this process), shares this
/// agent's config file (hence the same registry_dir), and is reachable
/// afterwards with the `send_to` tool. Opt-in: enable it in `[tools] enabled`.
pub struct SpawnTool;

#[derive(Debug, Deserialize)]
struct SpawnArgs {
    /// Display name for the new agent (optional).
    #[serde(default)]
    name: Option<String>,
    /// Backend override for the new agent (optional).
    #[serde(default)]
    provider: Option<String>,
    /// Model override for the new agent (optional).
    #[serde(default)]
    model: Option<String>,
    /// Persona file path for the new agent (optional).
    #[serde(default)]
    persona: Option<String>,
    /// Group id for the new agent (optional). When omitted, the new agent
    /// inherits this agent's group.
    #[serde(default)]
    group: Option<String>,
    /// If set, an initial prompt delivered to the new agent once it is running
    /// (fire-and-forget). Use `send_to` for a reply.
    #[serde(default)]
    prompt: Option<String>,
    /// Whether the new agent ends its own session when its work is done
    /// (`--exit-when-idle`). Optional: when omitted, the configuration's
    /// `[spawn] exit_when_idle` decides (true by default).
    #[serde(default)]
    exit_when_idle: Option<bool>,
}

#[async_trait]
impl Tool for SpawnTool {
    fn name(&self) -> &str {
        "spawn"
    }

    fn description(&self) -> &str {
        "Create a new detached agent-cli peer that runs headless in its own session and does not depend on this process. It shares this agent's config (same registry), so you can reach it afterwards with send_to, see it with list_agents and stop it with stop_agent. The number of live children and the depth of the chain are limited; when a limit is reached this returns an error saying which. The peer exits by itself when its work is done (set exit_when_idle=false to keep it running). Optionally give it a name/provider/model/persona and an initial prompt, or the name of a [provider.<name>] section with api."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Display name for the new agent."},
                "provider": {"type": "string", "description": "Backend override (claude / claude-cli / codex / codex-cli / strata / maya / coralbricks / ollama / opencode / opencode-go / llama.cpp) or the name of a [provider.<name>] section with api."},
                "model": {"type": "string", "description": "Model override."},
                "persona": {"type": "string", "description": "Persona file path."},
                "group": {"type": "string", "description": "Group id for the new agent. Omit to inherit this agent's group."},
                "prompt": {"type": "string", "description": "Optional initial prompt delivered to the new agent (fire-and-forget)."},
                "exit_when_idle": {"type": "boolean", "description": "Whether the new agent ends its own session when its work is done. Omit for the configuration default (true: the peer exits once its queue is quiet)."}
            }
        })
    }

    async fn invoke(&self, args: Value, ctx: &ToolCtx) -> Result<ToolOutput> {
        let parsed: SpawnArgs = serde_json::from_value(args)?;

        // The bound comes first, so a refusal costs nothing and creates
        // nothing. Live children are counted from the registry, which prunes
        // dead peers as it reads — a child that exited has already freed its
        // slot.
        let live = crate::ipc::registry::children_of(&ctx.registry_dir, &ctx.self_id)
            .map(|c| c.len() as u32)
            .unwrap_or(0);
        if let crate::swarm::Allowance::Denied(why) =
            crate::swarm::spawn_allowance(live, ctx.ancestors.len() as u32, ctx.spawn_limits)
        {
            return Ok(ToolOutput::err(why));
        }

        let run_args = RunArgs {
            name: parsed.name,
            // Explicit group wins; otherwise inherit this agent's group.
            group: parsed
                .group
                .or_else(|| ctx.group.as_ref().map(|g| g.to_string())),
            provider: parsed.provider,
            model: parsed.model,
            persona: parsed.persona.map(std::path::PathBuf::from),
            auto_approve_tools: false,
            // The peer's exit-when-idle follows the configuration
            // (`[spawn] exit_when_idle`, carried in this agent's ToolCtx;
            // true by default) unless the tool call said otherwise — a
            // fire-and-forget spawn that stands by forever would otherwise
            // leak a process per spawn, and a call can still opt out.
            exit_when_idle: parsed.exit_when_idle.unwrap_or(ctx.spawn_exit_when_idle),
        };

        let mut chain = ctx.ancestors.clone();
        chain.push(ctx.self_id.clone());
        let entry = match crate::commands::spawn_detached(
            ctx.config_source.chain(),
            &ctx.registry_dir,
            &run_args,
            // The child's chain is this agent's chain plus this agent itself.
            &chain,
        )
        .await
        {
            Ok(e) => e,
            Err(e) => return Ok(ToolOutput::err(format!("spawn failed: {e}"))),
        };

        let base = format!(
            "spawned detached agent id={} name={} provider={} model={} socket={}",
            entry.id,
            entry.name.as_deref().unwrap_or("-"),
            entry.provider,
            entry.model,
            entry.socket.display()
        );

        if let Some(text) = parsed.prompt {
            let msg = IpcMessage::Prompt {
                from: ctx.self_id.clone(),
                from_name: None,
                text,
                reply_to: None,
            };
            match client::send(&entry.socket, &msg).await {
                Ok(IpcMessage::Ack { .. }) => {
                    Ok(ToolOutput::ok(format!("{base}; initial prompt delivered")))
                }
                Ok(other) => Ok(ToolOutput::ok(format!(
                    "{base}; initial prompt not acked: {other:?}"
                ))),
                Err(e) => Ok(ToolOutput::ok(format!(
                    "{base}; initial prompt failed: {e}"
                ))),
            }
        } else {
            Ok(ToolOutput::ok(base))
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tools/spawn.rs"]
mod tests;
