use super::*;
use crate::tools::tests::test_ctx as ctx;
use tempfile::TempDir;

#[tokio::test]
async fn write_creates_file() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("out.txt");
    let out = WriteTool
        .invoke(
            json!({"file_path": p.to_str().unwrap(), "content": "hello"}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(out.ok);
    assert_eq!(tokio::fs::read_to_string(&p).await.unwrap(), "hello");
}

#[tokio::test]
async fn write_overwrites_existing() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("out.txt");
    tokio::fs::write(&p, "old").await.unwrap();
    let out = WriteTool
        .invoke(
            json!({"file_path": p.to_str().unwrap(), "content": "new"}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(out.ok);
    assert_eq!(tokio::fs::read_to_string(&p).await.unwrap(), "new");
}

#[tokio::test]
async fn write_creates_parent_dirs() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("a/b/c.txt");
    let out = WriteTool
        .invoke(
            json!({"file_path": p.to_str().unwrap(), "content": "x"}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(out.ok);
    assert_eq!(tokio::fs::read_to_string(&p).await.unwrap(), "x");
}
