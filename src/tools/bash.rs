use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::time::timeout;

use crate::error::Result;
use crate::shell::ToolJob;
use crate::tools::{cut_output, Tool, ToolCtx, ToolOutput};

pub struct BashTool {
    pub default_timeout_ms: u64,
    pub max_output_kb: u64,
}

impl BashTool {
    pub fn new(default_timeout_ms: u64, max_output_kb: u64) -> Self {
        Self {
            default_timeout_ms,
            max_output_kb,
        }
    }
}

#[derive(Debug, Deserialize)]
struct BashArgs {
    command: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    run_in_background: bool,
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        "Execute a bash command. Returns stdout, stderr and exit_code as JSON."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The bash command to execute"},
                "description": {"type": "string", "description": "Clear, concise description of what the command does"},
                "timeout_ms": {"type": "integer", "description": "Max execution time in milliseconds"}
            },
            "required": ["command"]
        })
    }

    async fn invoke(&self, args: Value, _ctx: &ToolCtx) -> Result<ToolOutput> {
        let parsed: BashArgs = serde_json::from_value(args)?;
        if parsed.run_in_background {
            return Ok(ToolOutput::err(
                "run_in_background is not supported by the bash tool; use the monitor tool",
            ));
        }
        let _ = parsed.description; // informational only
        let to = parsed.timeout_ms.unwrap_or(self.default_timeout_ms);
        let mut job = match ToolJob::spawn(&parsed.command) {
            Ok(c) => c,
            Err(e) => return Ok(ToolOutput::err(format!("spawn error: {e}"))),
        };
        let mut out_pipe = job.child.stdout.take().expect("piped stdout");
        let mut err_pipe = job.child.stderr.take().expect("piped stderr");
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());

        let run = async {
            tokio::try_join!(
                out_pipe.read_to_end(&mut stdout),
                err_pipe.read_to_end(&mut stderr),
            )?;
            // Only now: a shell that has been waited for cannot be ended.
            job.child.wait().await
        };
        let status = match timeout(Duration::from_millis(to), run).await {
            Ok(Ok(s)) => {
                job.finished();
                s
            }
            Ok(Err(e)) => {
                return Ok(ToolOutput::err(format!("spawn error: {e}")));
            }
            Err(_) => {
                job.end().await;
                return Ok(ToolOutput::err(format!(
                    "timed out after {to} ms: {}",
                    parsed.command
                )));
            }
        };

        let max_bytes = (self.max_output_kb * 1024) as usize;
        let mut stdout = String::from_utf8_lossy(&stdout).to_string();
        let mut stderr = String::from_utf8_lossy(&stderr).to_string();
        cut_output(&mut stdout, max_bytes);
        cut_output(&mut stderr, max_bytes);
        let exit_code = status.code().unwrap_or(-1);
        let body = serde_json::to_string(&json!({
            "exit_code": exit_code,
            "stdout": stdout,
            "stderr": stderr,
        }))?;
        Ok(ToolOutput {
            ok: status.success(),
            content: body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_ctx as ctx;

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
}
