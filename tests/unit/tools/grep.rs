use super::*;
use crate::tools::tests::test_ctx as ctx;
use tempfile::TempDir;

async fn setup() -> TempDir {
    let dir = TempDir::new().unwrap();
    tokio::fs::write(dir.path().join("a.txt"), "alpha\nbeta\nGAMMA\n")
        .await
        .unwrap();
    tokio::fs::write(dir.path().join("b.log"), "gamma here\n")
        .await
        .unwrap();
    dir
}

#[tokio::test]
async fn grep_content_mode() {
    let dir = setup().await;
    let out = GrepTool
        .invoke(
            json!({"pattern": "beta", "path": dir.path().to_str().unwrap()}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(out.ok);
    assert!(out.content.contains("a.txt:2:beta"), "{}", out.content);
}

#[tokio::test]
async fn grep_files_with_matches_mode() {
    let dir = setup().await;
    let out = GrepTool
        .invoke(
            json!({"pattern": "gamma", "path": dir.path().to_str().unwrap(), "output_mode": "files_with_matches"}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(out.ok);
    // case-sensitive: only b.log has lowercase "gamma"
    assert!(out.content.contains("b.log"));
    assert!(!out.content.contains("a.txt"));
}

#[tokio::test]
async fn grep_count_mode() {
    let dir = setup().await;
    let out = GrepTool
        .invoke(
            json!({"pattern": "gamma", "path": dir.path().to_str().unwrap(), "output_mode": "count", "-i": true}),
            &ctx(),
        )
        .await
        .unwrap();
    assert_eq!(out.content, "2");
}

#[tokio::test]
async fn grep_case_insensitive() {
    let dir = setup().await;
    let out = GrepTool
        .invoke(
            json!({"pattern": "gamma", "path": dir.path().to_str().unwrap(), "-i": true}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(out.content.contains("GAMMA"));
}

#[tokio::test]
async fn grep_glob_filter() {
    let dir = setup().await;
    let out = GrepTool
        .invoke(
            json!({"pattern": "gamma", "path": dir.path().to_str().unwrap(), "-i": true, "glob": "*.txt", "output_mode": "files_with_matches"}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(out.content.contains("a.txt"));
    assert!(!out.content.contains("b.log"));
}

#[tokio::test]
async fn grep_with_huge_numbers() {
    let dir = setup().await;
    let file = dir.path().join("a.txt").display().to_string();
    for (option, expected) in [
        ("-A", "beta\nGAMMA"),
        ("-B", "alpha\nbeta"),
        ("-C", "alpha\nbeta\nGAMMA"),
        ("head_limit", "beta"),
    ] {
        let mut args = json!({"pattern": "beta", "path": file, "-n": false});
        args[option] = json!(u64::MAX);
        let out = GrepTool.invoke(args, &ctx()).await.unwrap();
        let found = out.content.replace(&format!("{file}:"), "");
        assert_eq!(found, expected, "{option}");
    }
}

#[tokio::test]
async fn a_single_file_is_named_as_it_was_given() {
    let dir = setup().await;
    let file = dir.path().join("a.txt").display().to_string();
    for (mode, expected) in [
        ("content", format!("{file}:2:beta")),
        ("files_with_matches", file.clone()),
    ] {
        let out = GrepTool
            .invoke(
                json!({"pattern": "beta", "path": file, "output_mode": mode}),
                &ctx(),
            )
            .await
            .unwrap();
        assert_eq!(out.content, expected);
    }
}

/// The refusal is there at once: the first read of a file would have to be
/// waited for.
#[tokio::test]
async fn an_unknown_output_mode_is_refused_before_the_search() {
    use futures::FutureExt;
    let dir = setup().await;
    let out = GrepTool
        .invoke(
            json!({"pattern": "beta", "path": dir.path().to_str().unwrap(), "output_mode": "lines"}),
            &ctx(),
        )
        .now_or_never()
        .expect("no file is read")
        .unwrap();
    assert!(!out.ok);
    assert_eq!(out.content, "invalid output_mode: lines");
}

/// The model is told what the limit counts, and it counts only that.
#[tokio::test]
async fn head_limit_is_for_the_lines_of_content_mode() {
    let schema = GrepTool.schema();
    assert_eq!(
        schema["properties"]["head_limit"]["description"],
        "Limit number of result lines (`content` mode only)"
    );
    let dir = setup().await;
    for (mode, expected) in [("content", 1), ("files_with_matches", 2)] {
        let args = json!({"pattern": "a", "path": dir.path().to_str().unwrap(),
            "output_mode": mode, "head_limit": 1});
        let out = GrepTool.invoke(args, &ctx()).await.unwrap();
        assert_eq!(out.content.lines().count(), expected, "{mode}");
    }
}
