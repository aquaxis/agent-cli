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
#[path = "../../tests/unit/tools/bash.rs"]
mod tests;
