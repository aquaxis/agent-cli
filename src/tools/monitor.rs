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
#[path = "../../tests/unit/tools/monitor.rs"]
mod tests;
