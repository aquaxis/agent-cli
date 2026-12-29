use super::tests_support::{ctx, register};
use super::*;
use tempfile::TempDir;

#[tokio::test]
async fn lists_only_this_agent_s_own_tree() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let me = register(dir, "me", &[]).await;
    let child = register(dir, "child", std::slice::from_ref(&me)).await;
    let _grandchild = register(dir, "grandchild", &[me.clone(), child.clone()]).await;
    // A peer someone else created, and the agent that created it.
    let other = register(dir, "other", &[]).await;
    let _others_child = register(dir, "others-child", std::slice::from_ref(&other)).await;

    let out = ListAgentsTool
        .invoke(json!({}), &ctx(dir, me.clone(), &[]))
        .await
        .unwrap();
    assert!(out.ok);
    assert!(out.content.contains("name=child"), "{}", out.content);
    assert!(out.content.contains("name=grandchild"), "{}", out.content);
    assert!(
        !out.content.contains("name=other"),
        "another agent's tree must not appear: {}",
        out.content
    );
    assert!(out.content.contains("depth=2"), "{}", out.content);
    assert!(out.content.contains("child"), "{}", out.content);
    assert!(
        out.content.contains("descendant (via child)"),
        "a grandchild is described through the child that owns it: {}",
        out.content
    );
}

#[tokio::test]
async fn scope_children_stops_at_the_first_level() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let me = register(dir, "me", &[]).await;
    let child = register(dir, "child", std::slice::from_ref(&me)).await;
    let _grandchild = register(dir, "grandchild", &[me.clone(), child.clone()]).await;

    let out = ListAgentsTool
        .invoke(json!({"scope": "children"}), &ctx(dir, me, &[]))
        .await
        .unwrap();
    assert!(out.ok);
    assert!(out.content.contains("name=child"));
    assert!(!out.content.contains("name=grandchild"), "{}", out.content);
}

#[tokio::test]
async fn an_empty_tree_is_an_answer_not_an_error() {
    let tmp = TempDir::new().unwrap();
    let me = register(tmp.path(), "me", &[]).await;
    let out = ListAgentsTool
        .invoke(json!({}), &ctx(tmp.path(), me, &[]))
        .await
        .unwrap();
    assert!(out.ok, "no children is not a failure");
    assert!(out.content.contains("no agents below this one"));
}

#[tokio::test]
async fn a_descendant_whose_parent_has_gone_is_still_listed() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let me = register(dir, "me", &[]).await;
    let child = register(dir, "child", std::slice::from_ref(&me)).await;
    let _grandchild = register(dir, "grandchild", &[me.clone(), child.clone()]).await;
    // The middle agent exits: its files go, the grandchild keeps running.
    std::fs::remove_file(dir.join(format!("{}.json", child.as_str()))).unwrap();

    let out = ListAgentsTool
        .invoke(json!({}), &ctx(dir, me, &[]))
        .await
        .unwrap();
    assert!(out.ok);
    assert!(
        out.content.contains("name=grandchild"),
        "an orphaned descendant is still ours to manage: {}",
        out.content
    );
    assert!(
        out.content.contains("no longer running"),
        "and it is marked as such: {}",
        out.content
    );
}
