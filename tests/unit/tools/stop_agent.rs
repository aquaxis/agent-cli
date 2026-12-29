use super::*;
use crate::id::AgentId;
use crate::ipc::registry::RegistryEntry;
use crate::tools::list_agents::tests_support::{ctx, register};
use chrono::Utc;
use std::path::PathBuf;
use tempfile::TempDir;

#[tokio::test]
async fn an_agent_outside_the_tree_is_refused() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let me = register(dir, "me", &[]).await;
    let other_root = register(dir, "other", &[]).await;
    let sibling = register(dir, "sibling", std::slice::from_ref(&other_root)).await;

    for (key, expect) in [
        ("other", "you did not create it"),
        ("sibling", "you did not create it"),
    ] {
        let out = StopAgentTool
            .invoke(json!({ "agent": key }), &ctx(dir, me.clone(), &[]))
            .await
            .unwrap();
        assert!(!out.ok, "{key} must be refused: {}", out.content);
        assert!(out.content.contains(expect), "{}", out.content);
    }
    // Nothing was stopped: both are still registered.
    let live = registry::list_entries(dir).unwrap();
    assert!(live.iter().any(|e| e.id.as_str() == other_root.as_str()));
    assert!(live.iter().any(|e| e.id.as_str() == sibling.as_str()));
}

#[tokio::test]
async fn the_agent_that_created_me_is_refused_by_name() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let parent = register(dir, "parent", &[]).await;
    let me = register(dir, "me", std::slice::from_ref(&parent)).await;

    let out = StopAgentTool
        .invoke(
            json!({"agent": "parent"}),
            &ctx(dir, me, std::slice::from_ref(&parent)),
        )
        .await
        .unwrap();
    assert!(!out.ok);
    assert!(
        out.content.contains("the agent that created you"),
        "{}",
        out.content
    );
}

#[tokio::test]
async fn stopping_myself_is_refused() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let me = register(dir, "me", &[]).await;
    let out = StopAgentTool
        .invoke(json!({"agent": "me"}), &ctx(dir, me, &[]))
        .await
        .unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("this agent itself"), "{}", out.content);
}

#[tokio::test]
async fn an_unknown_agent_is_refused_and_says_so() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let me = register(dir, "me", &[]).await;
    let out = StopAgentTool
        .invoke(json!({"agent": "ghost"}), &ctx(dir, me, &[]))
        .await
        .unwrap();
    assert!(!out.ok);
    assert!(
        out.content.contains("no running agent matches"),
        "{}",
        out.content
    );
}

#[test]
fn the_permission_rule_admits_a_descendant_and_nothing_else() {
    let me = AgentId::new();
    let child = AgentId::new();
    let outsider = AgentId::new();
    let parent = AgentId::new();

    let entry = |id: &AgentId, ancestors: &[AgentId]| RegistryEntry {
        id: id.clone(),
        name: None,
        group: None,
        pid: 1,
        started_at: Utc::now(),
        provider: "ollama".into(),
        model: "m".into(),
        socket: PathBuf::from("/tmp/x.sock"),
        persona: None,
        ancestors: ancestors.to_vec(),
        turn: None,
    };

    // A direct child and a grandchild are ours, whoever is in between.
    assert!(stop_permission(&entry(&child, std::slice::from_ref(&me)), &me, &[], "child").is_ok());
    let grandchild = AgentId::new();
    assert!(stop_permission(
        &entry(&grandchild, &[me.clone(), child.clone()]),
        &me,
        &[],
        "grandchild"
    )
    .is_ok());

    // Someone else's agent, our own parent and ourselves are not.
    let err = stop_permission(&entry(&outsider, &[]), &me, &[], "outsider").unwrap_err();
    assert!(err.contains("you did not create it"), "{err}");
    let err = stop_permission(
        &entry(&parent, &[]),
        &me,
        std::slice::from_ref(&parent),
        "parent",
    )
    .unwrap_err();
    assert!(err.contains("the agent that created you"), "{err}");
    let err = stop_permission(&entry(&me, &[]), &me, &[], "me").unwrap_err();
    assert!(err.contains("this agent itself"), "{err}");
}

/// A child that acknowledges the request, and ends `after` it or not at all.
async fn stop_a_child_that_ends(after: Option<std::time::Duration>) -> String {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let me = register(dir, "me", &[]).await;
    let child = register(dir, "child", std::slice::from_ref(&me)).await;
    let socket = dir.join(format!("{}.sock", child.as_str()));
    std::fs::remove_file(&socket).unwrap();
    let _server = crate::ipc::server::IpcServer::bind(socket.clone())
        .await
        .unwrap();
    if let Some(after) = after {
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            std::fs::remove_file(socket).unwrap();
        });
    }
    let out = StopAgentTool
        .invoke(json!({"agent": "child"}), &ctx(dir, me, &[]))
        .await
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains(child.as_str()), "{}", out.content);
    assert!(out.content.contains("(name=child)"), "{}", out.content);
    out.content
}

#[tokio::test]
async fn an_agent_that_is_gone_is_reported_as_stopped() {
    let said = stop_a_child_that_ends(Some(std::time::Duration::from_millis(300))).await;
    assert!(said.starts_with("stopped "), "{said}");
}

#[tokio::test]
async fn an_agent_that_still_runs_is_not_reported_as_stopped() {
    let said = stop_a_child_that_ends(None).await;
    assert!(!said.contains("stopped"), "{said}");
    assert!(said.contains("still finishing"), "{said}");
}
