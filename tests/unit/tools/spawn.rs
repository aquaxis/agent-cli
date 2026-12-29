use super::*;
use crate::id::AgentId;

#[test]
fn spawn_tool_metadata() {
    let t = SpawnTool;
    assert_eq!(t.name(), "spawn");
    let schema = t.schema();
    assert_eq!(schema["type"], "object");
    // All fields optional: no "required" array.
    assert!(schema.get("required").is_none());
    assert!(schema["properties"].get("name").is_some());
    assert!(schema["properties"].get("group").is_some());
    assert!(schema["properties"].get("prompt").is_some());
}

/// The `provider` argument names the known kinds and, since a section of
/// the configuration file can be a provider, what else the name may be.
/// Both descriptions are pinned so the clause stays in the tool the
/// agent reads (and in the JSON schema it is sent in).
#[test]
fn the_spawn_provider_descriptions_name_the_configured_sections_too() {
    let description = SpawnTool.description();
    assert!(
        description.contains("or the name of a [provider.<name>] section with api"),
        "{description}"
    );
    let schema = SpawnTool.schema();
    let provider = schema["properties"]["provider"]["description"]
        .as_str()
        .unwrap();
    assert!(
        provider.contains("(claude / claude-cli / codex / codex-cli / strata / maya / coralbricks / ollama / opencode / opencode-go / llama.cpp) or the name of a [provider.<name>] section with api."),
        "{provider}"
    );
}

#[test]
fn spawn_args_all_optional() {
    // An empty object deserializes (every field defaults to None).
    let parsed: SpawnArgs = serde_json::from_value(json!({})).unwrap();
    assert!(parsed.name.is_none());
    assert!(parsed.provider.is_none());
    assert!(parsed.group.is_none());
    assert!(parsed.prompt.is_none());
}

/// At a limit the tool refuses with the reason and creates nothing. The
/// registry directory does not exist, so any attempt to spawn would be
/// visible: a denial must happen before that.
#[tokio::test]
async fn the_tool_refuses_at_each_limit_without_creating_anything() {
    use crate::swarm::SpawnLimits;
    use crate::tools::list_agents::tests_support::{ctx, register};
    use tempfile::TempDir;

    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let me = register(dir, "me", &[]).await;
    let _c1 = register(dir, "c1", std::slice::from_ref(&me)).await;
    let _c2 = register(dir, "c2", std::slice::from_ref(&me)).await;

    // Two live children against a limit of two.
    let mut at_child_limit = ctx(dir, me.clone(), &[]);
    at_child_limit.spawn_limits = SpawnLimits {
        max_children: 2,
        max_depth: 4,
        exit_when_idle: true,
    };
    let out = SpawnTool.invoke(json!({}), &at_child_limit).await.unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(
        out.content.contains("child limit reached"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("2 live child agent(s)"),
        "{}",
        out.content
    );

    // An agent as deep as the chain is allowed to go.
    let ancestors = vec![AgentId::new(), AgentId::new()];
    let mut at_depth_limit = ctx(dir, AgentId::new(), &ancestors);
    at_depth_limit.spawn_limits = SpawnLimits {
        max_children: 4,
        max_depth: 2,
        exit_when_idle: true,
    };
    let out = SpawnTool.invoke(json!({}), &at_depth_limit).await.unwrap();
    assert!(!out.ok, "{}", out.content);
    assert!(
        out.content.contains("depth limit reached"),
        "{}",
        out.content
    );

    // Nothing new was registered by either refusal.
    let live = crate::ipc::registry::list_entries(dir).unwrap();
    assert_eq!(live.len(), 3, "no agent may be created by a refused call");
}

#[test]
fn spawn_args_parses_group() {
    let parsed: SpawnArgs = serde_json::from_value(json!({"group": "team"})).unwrap();
    assert_eq!(parsed.group.as_deref(), Some("team"));
}
