use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

use crate::config::Config;
use crate::error::Result;
use crate::tools::{Tool, ToolCtx, ToolOutput};

/// Bound for one websearch exchange (connect, response and body read) — the
/// same total-duration shape `webfetch` uses. The turn model is strictly
/// serial, so an unbounded HTTP call here parks the agent's whole queue: a
/// search endpoint that accepts and then stalls forever would surface as the
/// "peer prompt never starts processing" field shape instead of a timed-out
/// tool result.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(60);

/// One POST to the search endpoint and the response read, bounded by
/// `timeout` across all of it. Error texts are the tool's caller-facing ones
/// ("websearch request failed", "websearch read failed").
async fn search_exchange(
    endpoint: &str,
    req_body: Value,
    timeout: Duration,
) -> std::result::Result<(reqwest::StatusCode, String), String> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .post(endpoint)
        .json(&req_body)
        .send()
        .await
        .map_err(|e| format!("websearch request failed: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("websearch read failed: {e}"))?;
    Ok((status, text))
}

pub struct WebSearchTool {
    cfg: Config,
}

impl WebSearchTool {
    pub fn new(cfg: Config) -> Self {
        Self { cfg }
    }
}

#[derive(Debug, Deserialize)]
struct WebSearchArgs {
    query: String,
    #[serde(default)]
    allowed_domains: Option<Vec<String>>,
    #[serde(default)]
    blocked_domains: Option<Vec<String>>,
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "websearch"
    }

    fn description(&self) -> &str {
        "Run a web search and return result entries (title, url, snippet). Requires [tools.websearch] configuration (api key + endpoint)."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Search query"},
                "allowed_domains": {"type": "array", "items": {"type": "string"}, "description": "Only include results from these domains"},
                "blocked_domains": {"type": "array", "items": {"type": "string"}, "description": "Exclude results from these domains"}
            },
            "required": ["query"]
        })
    }

    async fn invoke(&self, args: Value, _ctx: &ToolCtx) -> Result<ToolOutput> {
        let parsed: WebSearchArgs = serde_json::from_value(args)?;
        let ws = &self.cfg.tools.websearch;
        let endpoint = match &ws.endpoint {
            Some(e) => e.clone(),
            None => {
                return Ok(ToolOutput::err(
                    "websearch not configured: set [tools.websearch] endpoint and api_key_env in the config",
                ))
            }
        };
        let key_env = match &ws.api_key_env {
            Some(e) => e.clone(),
            None => {
                return Ok(ToolOutput::err(
                    "websearch not configured: set [tools.websearch] api_key_env in the config",
                ))
            }
        };
        let api_key = match std::env::var(&key_env) {
            Ok(v) if !v.is_empty() => v,
            _ => {
                return Ok(ToolOutput::err(format!(
                    "websearch api key not set in env var {key_env}"
                )))
            }
        };

        let provider = ws.provider.clone().unwrap_or_else(|| "tavily".to_string());
        let req_body = match provider.as_str() {
            "tavily" => json!({
                "api_key": api_key,
                "query": parsed.query,
                "include_domains": parsed.allowed_domains.unwrap_or_default(),
                "exclude_domains": parsed.blocked_domains.unwrap_or_default(),
            }),
            other => {
                return Ok(ToolOutput::err(format!(
                    "unsupported websearch provider: {other} (supported: tavily)"
                )))
            }
        };

        let (status, text) = match search_exchange(&endpoint, req_body, SEARCH_TIMEOUT).await {
            Ok(ok) => ok,
            Err(message) => return Ok(ToolOutput::err(message)),
        };
        if !status.is_success() {
            return Ok(ToolOutput::err(format!(
                "websearch HTTP {status}: {}",
                text.chars().take(500).collect::<String>()
            )));
        }
        let v: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => return Ok(ToolOutput::err(format!("websearch bad response: {e}"))),
        };
        // Tavily returns { results: [ { title, url, content } ] }
        let results = v
            .get("results")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = String::new();
        for r in results {
            let title = r.get("title").and_then(|t| t.as_str()).unwrap_or("");
            let url = r.get("url").and_then(|u| u.as_str()).unwrap_or("");
            let snippet = r
                .get("content")
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .replace('\n', " ");
            out.push_str(&format!("- {}: {}\n  {}\n", title, url, snippet));
        }
        if out.is_empty() {
            out = "no results".to_string();
        }
        Ok(ToolOutput::ok(out))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tools/websearch.rs"]
mod tests;
