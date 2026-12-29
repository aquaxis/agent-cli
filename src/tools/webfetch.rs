use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::Result;
use crate::tools::{cut_output, Tool, ToolCtx, ToolOutput};

/// The whole request — connect, response and body read — is bounded so a
/// stalled or silent server cannot park the turn forever. A turn that never
/// ends is the worst failure mode this tool can cause: the agent's input is
/// strictly serial, so every later prompt (including peer prompts) sits
/// unprocessed for as long as the invocation blocks.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

pub struct WebFetchTool;

#[derive(Debug, Deserialize)]
struct WebFetchArgs {
    url: String,
    prompt: String,
}

/// Minimal HTML-to-text conversion: strip script/style blocks, drop tags,
/// collapse whitespace, decode a few common entities. Not a full converter,
/// but enough for the LLM to reason over fetched page text.
fn html_to_text(html: &str) -> String {
    // Remove script/style/noscript blocks entirely (no backreferences — the Rust
    // regex crate does not support them, so list the closing tags explicitly).
    let strip_re = regex::Regex::new(
        r"(?si)<script[^>]*>.*?</script>|<style[^>]*>.*?</style>|<noscript[^>]*>.*?</noscript>",
    )
    .unwrap();
    let s = strip_re.replace_all(html, " ");
    // Drop all remaining tags.
    let tag_re = regex::Regex::new("(?s)<[^>]+>").unwrap();
    let s = tag_re.replace_all(&s, " ");
    // Decode a handful of common entities.
    let s = s
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    let ws_re = regex::Regex::new(r"[ \t\f\v]+").unwrap();
    let s = ws_re.replace_all(&s, " ");
    let s = s.replace(" \n", "\n").replace("\n ", "\n");
    let nl_re = regex::Regex::new(r"\n{3,}").unwrap();
    let s = nl_re.replace_all(&s, "\n\n");
    s.trim().to_string()
}

/// Up to five redirects on the same host. The permission rules and the user have
/// only seen the host of the first address, so another one needs a call of its own.
fn same_host_redirects() -> reqwest::redirect::Policy {
    let limited = reqwest::redirect::Policy::limited(5);
    reqwest::redirect::Policy::custom(move |attempt| {
        let from = attempt.previous().last().and_then(|url| url.host_str());
        if from == attempt.url().host_str() {
            limited.redirect(attempt)
        } else {
            attempt.stop()
        }
    })
}

/// What the model is told about a redirect that was not followed.
fn not_followed(url: &str, to: &reqwest::Url) -> String {
    let short = |text: &str, max| {
        let end = text.floor_char_boundary(max);
        match end < text.len() {
            true => format!("{}...", &text[..end]),
            false => text.to_string(),
        }
    };
    let shown = short(to.as_str(), 2_000);
    let advice = if !matches!(to.scheme(), "http" | "https") {
        "which is no web address"
    } else if shown != to.as_str() {
        "which is another host. The address is too long to be shown in full"
    } else {
        "which is another host. Call webfetch with that address if you want it"
    };
    let url = short(url, 500);
    format!("not followed: {url} redirects to {shown}, {advice}")
}

/// Where a redirect that was not followed leads. The other 3xx answers are none.
fn redirect_target(resp: &reqwest::Response) -> Option<reqwest::Url> {
    if !matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let to = resp.headers().get(reqwest::header::LOCATION)?;
    resp.url().join(to.to_str().ok()?).ok()
}

/// Fetch one http(s) URL to text, bounded by `timeout` across connect,
/// response and body read. Errors keep the report texts the tool showed
/// before ("fetch failed", "read failed", "HTTP <status>", "non-text
/// content-type") so a caller cannot tell the inline path from this one.
async fn http_body(url: &str, timeout: Duration) -> Result<String> {
    let client = reqwest::Client::builder()
        .redirect(same_host_redirects())
        // Covers connect, response and the (streamed) body read; a server
        // that accepts and then trickles or stalls forever surfaces here as
        // "timed out" instead of an immortal call.
        .timeout(timeout)
        .build()
        .map_err(|e| crate::error::AppError::Other(e.to_string()))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| crate::error::AppError::Other(format!("fetch failed: {e}")))?;
    let status = resp.status();
    if let Some(to) = redirect_target(&resp) {
        return Err(crate::error::AppError::Other(not_followed(url, &to)));
    }
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = resp
        .text()
        .await
        .map_err(|e| crate::error::AppError::Other(format!("read failed: {e}")))?;
    if !status.is_success() {
        return Err(crate::error::AppError::Other(format!(
            "HTTP {status}: {}",
            body.chars().take(500).collect::<String>()
        )));
    }
    if !ctype.contains("text") && !ctype.contains("html") && !ctype.contains("xml") {
        return Err(crate::error::AppError::Other(format!(
            "non-text content-type: {ctype}"
        )));
    }
    Ok(body)
}

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "webfetch"
    }

    fn description(&self) -> &str {
        "Fetch a URL, convert HTML to readable text, and return it so the model can answer a prompt against the content."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "URL to fetch (http is upgraded to https)"},
                "prompt": {"type": "string", "description": "Question to answer against the fetched content"}
            },
            "required": ["url", "prompt"]
        })
    }

    async fn invoke(&self, args: Value, _ctx: &ToolCtx) -> Result<ToolOutput> {
        let parsed: WebFetchArgs = serde_json::from_value(args)?;
        let url = if parsed.url.starts_with("http://") {
            format!("https://{}", &parsed.url[7..])
        } else {
            parsed.url.clone()
        };
        if !url.starts_with("https://") && !url.starts_with("file://") {
            return Ok(ToolOutput::err(format!(
                "webfetch requires an https:// (or file://) url: {}",
                parsed.url
            )));
        }

        let text = if let Some(rest) = url.strip_prefix("file://") {
            match tokio::fs::read_to_string(rest).await {
                Ok(c) => c,
                Err(e) => return Ok(ToolOutput::err(format!("read error: {e}"))),
            }
        } else {
            match http_body(&url, FETCH_TIMEOUT).await {
                Ok(t) => t,
                Err(e) => return Ok(ToolOutput::err(e.to_string())),
            }
        };

        let mut converted = html_to_text(&text);
        // Cap to a reasonable size to avoid blowing context.
        cut_output(&mut converted, 32_000);
        // Return the converted text; the main loop's LLM answers `prompt`.
        // Prefix with the prompt for traceability.
        let out = format!("prompt: {}\n\n{}", parsed.prompt, converted);
        Ok(ToolOutput::ok(out))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tools/webfetch.rs"]
mod tests;
