use super::*;
use crate::tools::tests::test_ctx as ctx;
use tempfile::TempDir;

async fn setup() -> TempDir {
    let dir = TempDir::new().unwrap();
    tokio::fs::write(dir.path().join("a.txt"), "x")
        .await
        .unwrap();
    tokio::fs::write(dir.path().join("b.rs"), "x")
        .await
        .unwrap();
    tokio::fs::create_dir(dir.path().join("sub")).await.unwrap();
    tokio::fs::write(dir.path().join("sub").join("c.txt"), "x")
        .await
        .unwrap();
    dir
}

#[tokio::test]
async fn glob_matches_pattern() {
    let dir = setup().await;
    let out = GlobTool
        .invoke(
            json!({"pattern": "**/*.txt", "path": dir.path().to_str().unwrap()}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(out.ok);
    let content = out.content;
    assert!(content.contains("a.txt"));
    assert!(content.contains("c.txt"));
    assert!(!content.contains("b.rs"));
}

#[tokio::test]
async fn glob_returns_sorted() {
    let dir = setup().await;
    let out = GlobTool
        .invoke(
            json!({"pattern": "*", "path": dir.path().to_str().unwrap()}),
            &ctx(),
        )
        .await
        .unwrap();
    // `*` matches only top-level files (literal separator), returned as
    // full sorted paths.
    let lines: Vec<&str> = out.content.lines().collect();
    assert_eq!(lines.len(), 2, "content: {}", out.content);
    assert!(lines[0].ends_with("a.txt"));
    assert!(lines[1].ends_with("b.rs"));
}

#[tokio::test]
async fn glob_count_mode() {
    let dir = setup().await;
    let out = GlobTool
        .invoke(
            json!({"pattern": "**/*.txt", "path": dir.path().to_str().unwrap(), "output_mode": "count"}),
            &ctx(),
        )
        .await
        .unwrap();
    assert_eq!(out.content, "2");
}
