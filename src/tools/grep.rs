use std::path::{Path, PathBuf};

use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::expand_path;
use crate::error::Result;
use crate::tools::{Tool, ToolCtx, ToolOutput};

pub struct GrepTool;

#[derive(Debug, Deserialize)]
struct GrepArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default = "default_output_mode")]
    output_mode: String,
    #[serde(default, rename = "-i")]
    case_insensitive: bool,
    #[serde(default = "default_true", rename = "-n")]
    line_numbers: bool,
    #[serde(default, rename = "-A")]
    after: Option<u64>,
    #[serde(default, rename = "-B")]
    before: Option<u64>,
    #[serde(default, rename = "-C")]
    context: Option<u64>,
    #[serde(default)]
    head_limit: Option<u64>,
}

fn default_output_mode() -> String {
    "content".to_string()
}

fn default_true() -> bool {
    true
}

/// What the result consists of.
#[derive(Clone, Copy, PartialEq)]
enum OutputMode {
    Content,
    FilesWithMatches,
    Count,
}

impl GrepArgs {
    /// The output mode, or the error for the model.
    fn mode(&self) -> std::result::Result<OutputMode, String> {
        match self.output_mode.as_str() {
            "content" => Ok(OutputMode::Content),
            "files_with_matches" => Ok(OutputMode::FilesWithMatches),
            "count" => Ok(OutputMode::Count),
            other => Err(format!("invalid output_mode: {other}")),
        }
    }

    /// The expression to search for, or the error for the model.
    fn line_pattern(&self) -> std::result::Result<Regex, String> {
        RegexBuilder::new(&self.pattern)
            .case_insensitive(self.case_insensitive)
            .build()
            .map_err(|e| format!("invalid regex: {e}"))
    }

    /// The filter for the file names, if one is given, or the error for the model.
    fn name_filter(&self) -> std::result::Result<Option<GlobMatcher>, String> {
        let Some(glob) = self.glob.as_deref() else {
            return Ok(None);
        };
        GlobBuilder::new(glob)
            .literal_separator(true)
            .build()
            .map(|g| Some(g.compile_matcher()))
            .map_err(|e| format!("invalid glob: {e}"))
    }

    /// How many lines to show before and after a match.
    fn context_lines(&self) -> (usize, usize) {
        let around = self.context.unwrap_or(0);
        (
            around.max(self.before.unwrap_or(0)) as usize,
            around.max(self.after.unwrap_or(0)) as usize,
        )
    }
}

/// The file itself, or every file below the directory.
fn files_under(base: &Path) -> Vec<PathBuf> {
    if base.is_file() {
        return vec![base.to_path_buf()];
    }
    walkdir::WalkDir::new(base)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .map(|e| e.path().to_path_buf())
        .collect()
}

/// What the search has found so far, for each of the output modes.
#[derive(Default)]
struct Found {
    files: Vec<String>,
    lines: Vec<String>,
    count: usize,
}

impl Found {
    /// Search the content of one file, which the output names `display`.
    fn search_file(
        &mut self,
        content: &str,
        display: String,
        re: &Regex,
        mode: OutputMode,
        args: &GrepArgs,
    ) {
        let (before, after) = args.context_lines();
        let all_lines: Vec<&str> = content.lines().collect();
        let mut file_matched = false;
        for (i, line) in all_lines.iter().enumerate() {
            if !re.is_match(line) {
                continue;
            }
            self.count += 1;
            file_matched = true;
            if mode == OutputMode::Content {
                let lo = i.saturating_sub(before);
                let hi = (i + 1).saturating_add(after).min(all_lines.len());
                for (j, ctx_line) in all_lines[lo..hi].iter().enumerate() {
                    let ln = lo + j + 1;
                    if args.line_numbers {
                        self.lines.push(format!("{}:{}:{}", display, ln, ctx_line));
                    } else {
                        self.lines.push(format!("{}:{}", display, ctx_line));
                    }
                }
            }
        }
        if file_matched {
            self.files.push(display);
        }
    }

    /// The result in the output mode that was asked for.
    fn into_output(self, mode: OutputMode, head_limit: Option<u64>) -> ToolOutput {
        let body = match mode {
            OutputMode::Count => self.count.to_string(),
            OutputMode::FilesWithMatches => {
                let mut v = self.files;
                v.sort();
                v.dedup();
                v.join("\n")
            }
            OutputMode::Content => {
                let mut v = self.lines;
                if let Some(limit) = head_limit {
                    v.truncate(limit as usize);
                }
                v.join("\n")
            }
        };
        ToolOutput::ok(body)
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents for a regex pattern under a path. Supports glob filtering, case-insensitivity, line numbers and context lines. output_mode: content | files_with_matches | count."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Regular expression to search for"},
                "path": {"type": "string", "description": "File or directory to search in (default: current directory)"},
                "glob": {"type": "string", "description": "File-name glob filter"},
                "output_mode": {"type": "string", "enum": ["content", "files_with_matches", "count"], "default": "content"},
                "-i": {"type": "boolean", "description": "Case-insensitive match"},
                "-n": {"type": "boolean", "description": "Show line numbers in content mode", "default": true},
                "-A": {"type": "integer", "description": "Lines of context after a match"},
                "-B": {"type": "integer", "description": "Lines of context before a match"},
                "-C": {"type": "integer", "description": "Lines of context around a match"},
                "head_limit": {"type": "integer", "description": "Limit number of result lines (`content` mode only)"}
            },
            "required": ["pattern"]
        })
    }

    async fn invoke(&self, args: Value, _ctx: &ToolCtx) -> Result<ToolOutput> {
        let parsed: GrepArgs = serde_json::from_value(args)?;
        let re = match parsed.line_pattern() {
            Ok(re) => re,
            Err(why) => return Ok(ToolOutput::err(why)),
        };
        let name_filter = match parsed.name_filter() {
            Ok(filter) => filter,
            Err(why) => return Ok(ToolOutput::err(why)),
        };
        let mode = match parsed.mode() {
            Ok(mode) => mode,
            Err(why) => return Ok(ToolOutput::err(why)),
        };

        let base = match &parsed.path {
            Some(p) => expand_path(p)?,
            None => std::env::current_dir()?,
        };

        let mut found = Found::default();
        for path in files_under(&base) {
            if let Some(m) = &name_filter {
                let name = path
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                if !m.is_match(&name) {
                    continue;
                }
            }
            let content = match tokio::fs::read_to_string(&path).await {
                Ok(c) => c,
                Err(_) => continue, // skip binary/unreadable
            };
            // A single file is named as the caller named it: it has no name
            // relative to itself.
            let display = match &parsed.path {
                Some(given) if path == base => given.clone(),
                _ => path
                    .strip_prefix(&base)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .to_string(),
            };
            found.search_file(&content, display, &re, mode, &parsed);
        }
        Ok(found.into_output(mode, parsed.head_limit))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tools/grep.rs"]
mod tests;
