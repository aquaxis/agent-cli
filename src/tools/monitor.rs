use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::BufReader;
use tokio::process::Command;
use tokio::time::timeout;

use crate::agent::AgentEvent;
use crate::error::Result;
use crate::shell::{next_line, ToolJob};
use crate::tools::{Tool, ToolCtx, ToolOutput};

pub struct MonitorTool;

#[derive(Debug, Deserialize)]
struct MonitorArgs {
    command: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    run_in_background: bool,
}

#[async_trait]
impl Tool for MonitorTool {
    fn name(&self) -> &str {
        "monitor"
    }

    fn description(&self) -> &str {
        "Run a long-running shell command and collect its stdout lines as events, returning them when the command exits or the timeout elapses."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command whose stdout lines are streamed as events"},
                "description": {"type": "string", "description": "What is being monitored"},
                "timeout_ms": {"type": "integer", "description": "Kill the command after this many milliseconds"},
                "run_in_background": {"type": "boolean", "description": "Run detached; return immediately (best-effort)"}
            },
            "required": ["command"]
        })
    }

    async fn invoke(&self, args: Value, ctx: &ToolCtx) -> Result<ToolOutput> {
        let parsed: MonitorArgs = serde_json::from_value(args)?;
        let _ = parsed.description;

        if parsed.run_in_background {
            // Best-effort detached spawn: fire and forget. We cannot return a
            // durable handle in the single-output tool model, so acknowledge.
            let mut cmd = Command::new("bash");
            cmd.arg("-lc").arg(&parsed.command);
            cmd.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            match cmd.spawn() {
                Ok(_) => return Ok(ToolOutput::ok("spawned in background".to_string())),
                Err(e) => return Ok(ToolOutput::err(format!("spawn error: {e}"))),
            }
        }

        let to_ms = parsed.timeout_ms.unwrap_or(60_000);
        let mut job = match ToolJob::spawn(&parsed.command) {
            Ok(c) => c,
            Err(e) => return Ok(ToolOutput::err(format!("spawn error: {e}"))),
        };
        let stdout = job.child.stdout.take().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut stderr = job.child.stderr.take().expect("piped stderr");

        let mut collected: Vec<String> = Vec::new();
        let collect = async {
            let mut begun = Vec::new();
            while let Ok(Some(line)) = next_line(&mut reader, &mut begun).await {
                collected.push(line.clone());
                if let Some(tx) = &ctx.event_tx {
                    let _ = tx
                        .send(AgentEvent::ToolResult {
                            name: "monitor".to_string(),
                            ok: true,
                            output: line,
                        })
                        .await;
                }
            }
        };
        // Not part of the result, but a full pipe would stop the command.
        let drain = async {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            std::future::pending().await
        };
        let timed_out = timeout(Duration::from_millis(to_ms), async {
            tokio::select! {
                _ = collect => {}
                () = drain => {}
            }
        })
        .await
        .is_err();
        if timed_out {
            job.end().await;
        } else {
            let _ = job.child.kill().await;
            job.finished();
        }

        let mut body = collected.join("\n");
        if timed_out {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&format!("...[timed out after {to_ms} ms]"));
            Ok(ToolOutput::err(body))
        } else {
            Ok(ToolOutput::ok(body))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_ctx as ctx;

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
}
