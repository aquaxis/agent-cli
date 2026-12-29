use super::*;
use crate::tools::tests::test_ctx as ctx;

#[tokio::test]
async fn echo_works() {
    let tool = BashTool::new(5_000, 64);
    let out = tool
        .invoke(json!({"command": "echo hello"}), &ctx())
        .await
        .unwrap();
    assert!(out.ok);
    assert!(out.content.contains("hello"));
}

#[tokio::test]
async fn timeout_triggers() {
    let tool = BashTool::new(1_000, 64);
    let out = tool
        .invoke(json!({"command": "sleep 5", "timeout_ms": 1000}), &ctx())
        .await
        .unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("timed out"));
}

#[tokio::test]
async fn run_in_background_errors() {
    let tool = BashTool::new(5_000, 64);
    let out = tool
        .invoke(
            json!({"command": "echo hi", "run_in_background": true}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("monitor"));
}

#[tokio::test]
async fn a_limit_inside_a_character_does_not_split_it() {
    // 1024 is no multiple of the three bytes of `あ`.
    let print = "printf 'あ%.0s' $(seq 600)";
    let out = BashTool::new(5_000, 1)
        .invoke(json!({"command": format!("{print}; {print} >&2")}), &ctx())
        .await
        .unwrap();
    let body: Value = serde_json::from_str(&out.content).unwrap();
    let cut = format!("{}\n...[truncated]", "あ".repeat(341));
    assert_eq!(body["stdout"], cut);
    assert_eq!(body["stderr"], cut);
}

#[tokio::test]
async fn a_timed_out_command_is_ended_with_all_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let late = dir.path().join("late");
    let path = late.display();
    let command = format!("bash -c 'sleep 1.5; touch {path}'; true");
    let out = BashTool::new(500, 64)
        .invoke(json!({ "command": command }), &ctx())
        .await
        .unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("timed out after 500 ms"));
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(!late.exists(), "went on running");
}

#[test]
fn the_schema_offers_nothing_the_tool_refuses() {
    let schema = BashTool::new(1, 1).schema();
    assert!(schema["properties"].get("run_in_background").is_none());
}

/// The shell that started it has ended, so only the output pipe leads to it.
#[tokio::test]
async fn a_timed_out_command_is_ended_with_an_orphan_that_holds_its_output() {
    let dir = tempfile::tempdir().unwrap();
    let late = dir.path().join("late");
    let path = late.display();
    for orphan in [
        "(sleep 1.5; touch",
        "(setsid sh -c 'sleep 1.5; touch \"$0\"'",
    ] {
        let command = format!("{orphan} {path}) & exit 0");
        let out = BashTool::new(5_000, 64)
            .invoke(json!({"command": command, "timeout_ms": 500}), &ctx())
            .await
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert!(!late.exists(), "went on running: {command}");
    }
}
