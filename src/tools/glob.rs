use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::expand_path;
use crate::error::Result;
use crate::tools::{Tool, ToolCtx, ToolOutput};

pub struct GlobTool;

#[derive(Debug, Deserialize)]
struct GlobArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default = "default_output_mode")]
    output_mode: String,
}

fn default_output_mode() -> String {
    "content".to_string()
}

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Find files matching a glob pattern (supports *, **, ?, [..]) under a directory. Returns a sorted list of matching paths."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Glob pattern"},
                "path": {"type": "string", "description": "Directory to search in (default: current directory)"},
                "output_mode": {"type": "string", "enum": ["content", "files_with_matches", "count"], "description": "Result format", "default": "content"}
            },
            "required": ["pattern"]
        })
    }

    async fn invoke(&self, args: Value, _ctx: &ToolCtx) -> Result<ToolOutput> {
        let parsed: GlobArgs = serde_json::from_value(args)?;
        let base = match &parsed.path {
            Some(p) => expand_path(p)?,
            None => std::env::current_dir()?,
        };
        let glob = match globset::GlobBuilder::new(&parsed.pattern)
            .literal_separator(true)
            .build()
        {
            Ok(g) => g.compile_matcher(),
            Err(e) => return Ok(ToolOutput::err(format!("invalid pattern: {e}"))),
        };
        let mut matches: Vec<String> = Vec::new();
        for entry in walkdir::WalkDir::new(&base)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(&base)
                .unwrap_or(entry.path())
                .to_string_lossy()
                .to_string();
            if glob.is_match(&rel) || glob.is_match(entry.path()) {
                matches.push(entry.path().to_string_lossy().to_string());
            }
        }
        matches.sort();
        matches.dedup();
        let body = match parsed.output_mode.as_str() {
            "count" => matches.len().to_string(),
            "files_with_matches" | "content" => matches.join("\n"),
            other => return Ok(ToolOutput::err(format!("invalid output_mode: {other}"))),
        };
        Ok(ToolOutput::ok(body))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tools/glob.rs"]
mod tests;
