use super::*;
use crate::tools::tests::test_ctx as ctx;

#[tokio::test]
async fn monitor_collects_output_lines() {
    let out = MonitorTool
        .invoke(
            json!({"command": "printf 'line1\\nline2\\n'", "timeout_ms": 5000}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("line1"));
    assert!(out.content.contains("line2"));
}

#[tokio::test]
async fn monitor_timeout_returns_partial() {
    let out = MonitorTool
        .invoke(
            json!({"command": "echo before; sleep 5; echo ZZZ_SHOULD_NOT_APPEAR", "timeout_ms": 500}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(!out.ok);
    assert!(out.content.contains("before"), "content: {}", out.content);
    assert!(
        out.content.contains("timed out"),
        "content: {}",
        out.content
    );
    assert!(
        !out.content.contains("ZZZ_SHOULD_NOT_APPEAR"),
        "content: {}",
        out.content
    );
}

#[tokio::test]
async fn a_timed_out_command_is_ended_with_all_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let late = dir.path().join("late");
    // The shell waits for a second one, which does the work.
    let command = format!("bash -c 'sleep 1.5; touch {}'; true", late.display());
    let out = MonitorTool
        .invoke(json!({"command": command, "timeout_ms": 500}), &ctx())
        .await
        .unwrap();
    assert!(!out.ok);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(!late.exists(), "went on running");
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
        let out = MonitorTool
            .invoke(json!({"command": command, "timeout_ms": 500}), &ctx())
            .await
            .unwrap();
        assert!(!out.ok, "{}", out.content);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert!(!late.exists(), "went on running: {command}");
    }
}

#[tokio::test]
async fn a_line_that_is_not_utf8_does_not_stop_the_command() {
    let command = "printf 'a\\n\\377b\\r\\n\\nc'";
    let out = MonitorTool
        .invoke(json!({"command": command, "timeout_ms": 5_000}), &ctx())
        .await
        .unwrap();
    assert_eq!((out.ok, out.content.as_str()), (true, "a\n\u{fffd}b\n\nc"));
}

#[tokio::test]
async fn a_huge_timeout_is_no_error() {
    let out = MonitorTool
        .invoke(
            json!({"command": "echo done", "timeout_ms": u64::MAX}),
            &ctx(),
        )
        .await
        .unwrap();
    assert_eq!((out.ok, out.content.as_str()), (true, "done"));
}

#[tokio::test]
async fn much_output_on_stderr_does_not_stop_the_command() {
    let command = "printf '%0300000d' 0 >&2; echo done";
    let out = MonitorTool
        .invoke(json!({"command": command, "timeout_ms": 5_000}), &ctx())
        .await
        .unwrap();
    assert_eq!((out.ok, out.content.as_str()), (true, "done"));
}
