use super::*;
use crate::tools::tests::test_ctx as ctx;
use tempfile::TempDir;

async fn setup(content: &str) -> (TempDir, std::path::PathBuf) {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("f.txt");
    tokio::fs::write(&p, content).await.unwrap();
    (dir, p)
}

#[tokio::test]
async fn edit_unique_replace() {
    let (dir, p) = setup("foo bar baz").await;
    let out = EditTool
        .invoke(
            json!({"file_path": p.to_str().unwrap(), "old_string": "bar", "new_string": "QUX"}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert_eq!(tokio::fs::read_to_string(&p).await.unwrap(), "foo QUX baz");
    drop(dir);
}

#[tokio::test]
async fn edit_replace_all() {
    let (dir, p) = setup("x x x").await;
    let out = EditTool
        .invoke(
            json!({"file_path": p.to_str().unwrap(), "old_string": "x", "new_string": "y", "replace_all": true}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(out.ok);
    assert_eq!(tokio::fs::read_to_string(&p).await.unwrap(), "y y y");
    drop(dir);
}

#[tokio::test]
async fn edit_non_unique_errors() {
    let (dir, p) = setup("a a a").await;
    let out = EditTool
        .invoke(
            json!({"file_path": p.to_str().unwrap(), "old_string": "a", "new_string": "b"}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("not unique"));
    drop(dir);
}

#[tokio::test]
async fn edit_missing_old_string_errors() {
    let (dir, p) = setup("hello").await;
    let out = EditTool
        .invoke(
            json!({"file_path": p.to_str().unwrap(), "old_string": "nope", "new_string": "x"}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("not found"));
    drop(dir);
}
