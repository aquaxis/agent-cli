//! The stdout lines of `claude`, mapped to the events of agent-cli.

use serde_json::Value;

use crate::ai::claude::{handle_frame, ClaudeParseState};
use crate::ai::hosted::MCP_SERVER;
use crate::ai::ProviderEvent;

/// Keeps the texts of successive assistant messages of a turn apart.
#[derive(Default)]
struct Joiner {
    /// Line feeds at the end of the text so far, two at the most.
    trailing: usize,
    any: bool,
    /// Another message has begun since the last text.
    pending: bool,
}

impl Joiner {
    fn message_starts(&mut self) {
        self.pending = self.any;
    }

    /// `delta`, with what is missing of a blank line in front of it when it is
    /// the first text of a further message.
    fn join(&mut self, delta: String) -> String {
        if delta.is_empty() {
            return delta;
        }
        let only_feeds = delta.bytes().all(|b| b == b'\n');
        let leading = delta.bytes().take_while(|b| *b == b'\n').count();
        let mut text = delta;
        if self.pending && !only_feeds {
            let missing = 2usize.saturating_sub(self.trailing + leading);
            text.insert_str(0, &"\n".repeat(missing));
            self.pending = false;
        }
        self.trailing = if only_feeds {
            self.trailing + leading
        } else {
            text.bytes().rev().take_while(|b| *b == b'\n').count()
        }
        .min(2);
        self.any = true;
        text
    }
}

/// Parser state carried across the lines of one turn.
#[derive(Default)]
pub(crate) struct LineState {
    claude: ClaudeParseState,
    joiner: Joiner,
    /// The first line that was not JSON: the only explanation there is when
    /// the child ends without a result and without a word on stderr.
    pub(super) stray: Option<String>,
}

pub(crate) struct LineOutcome {
    pub events: Vec<ProviderEvent>,
    pub turn_done: bool,
}

impl LineOutcome {
    fn empty() -> Self {
        Self {
            events: Vec::new(),
            turn_done: false,
        }
    }
}

/// Map one stdout line of `claude` to agent-cli events.
///
/// `partial` reflects `--include-partial-messages`: when set, the text arrives
/// as `stream_event` deltas; otherwise it is taken from the `result` line. The
/// `assistant` message repeats it and is never a source, to avoid emitting the
/// text twice.
pub(crate) fn map_line(line: &str, st: &mut LineState, partial: bool) -> LineOutcome {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return LineOutcome::empty();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(v) => map_value(&v, st, partial),
        Err(e) => {
            // A stray non-JSON line (a warning, a banner) must not kill a turn.
            tracing::debug!(target: "agent_cli::ai::claude_code", error = %e, line = %trimmed, "unparsable line ignored");
            st.stray.get_or_insert_with(|| excerpt(trimmed));
            LineOutcome::empty()
        }
    }
}

pub(crate) fn map_value(v: &Value, st: &mut LineState, partial: bool) -> LineOutcome {
    let mut events = Vec::new();
    match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
        // Anthropic SSE, wrapped. Reuse the Claude parser for text/thinking
        // deltas; drop its Done (message_stop ends a message, not a turn —
        // a delegation turn contains several) and its ToolUse (see below).
        "stream_event" => {
            if let Some(event) = v.get("event") {
                if event.get("type").and_then(|t| t.as_str()) == Some("message_start") {
                    st.joiner.message_starts();
                }
                let outcome = handle_frame(&event.to_string(), &mut st.claude);
                for ev in outcome.events {
                    match ev {
                        ProviderEvent::Text { delta } => events.push(ProviderEvent::Text {
                            delta: st.joiner.join(delta),
                        }),
                        ProviderEvent::Thinking { .. } => events.push(ev),
                        _ => {}
                    }
                }
            }
        }
        "assistant" => {
            for block in blocks(v) {
                // NEVER converted to ProviderEvent::ToolUse: Claude Code has
                // already executed it, so handing it to the agent loop would
                // run the same command a second time.
                if block.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                    tracing::debug!(
                        target: "agent_cli::ai::claude_code",
                        tool = block.get("name").and_then(|n| n.as_str()).unwrap_or(""),
                        "tool executed by Claude Code"
                    );
                }
            }
        }
        // Echo of a tool result Claude Code produced for itself.
        "user" => {
            tracing::debug!(target: "agent_cli::ai::claude_code", "tool result echo");
        }
        "result" => {
            if let Some(message) = result_error(v) {
                events.push(ProviderEvent::Error { message });
            } else if !partial {
                if let Some(text) = v.get("result").and_then(|r| r.as_str()) {
                    events.push(ProviderEvent::Text {
                        delta: text.to_string(),
                    });
                }
            }
            tracing::debug!(
                target: "agent_cli::ai::claude_code",
                cost_usd = v.get("total_cost_usd").and_then(|c| c.as_f64()).unwrap_or(0.0),
                num_turns = v.get("num_turns").and_then(|n| n.as_u64()).unwrap_or(0),
                "turn complete"
            );
            events.push(ProviderEvent::Done);
            return LineOutcome {
                events,
                turn_done: true,
            };
        }
        // system / rate_limit_event / anything a later release adds.
        _ => {}
    }
    LineOutcome {
        events,
        turn_done: false,
    }
}

/// The message of a failed `result` line, `None` for a successful one. The
/// text is in `result` or, when the turn did not get as far as a reply, in
/// `errors[]`; the subtype is what remains when both are empty.
fn result_error(v: &Value) -> Option<String> {
    let subtype = v.get("subtype").and_then(|s| s.as_str()).unwrap_or("");
    let failed = v.get("is_error").and_then(|e| e.as_bool()).unwrap_or(false)
        || subtype.starts_with("error");
    if !failed {
        return None;
    }
    let errors = v.get("errors").and_then(|e| e.as_array());
    let mut parts: Vec<String> = Vec::new();
    for item in v
        .get("result")
        .into_iter()
        .chain(errors.into_iter().flatten())
    {
        let text = match item {
            Value::Null => continue,
            Value::String(s) => s.trim().to_string(),
            other => other.to_string(),
        };
        if !text.is_empty() && !parts.contains(&text) {
            parts.push(text);
        }
    }
    Some(match (parts.is_empty(), subtype.is_empty()) {
        (false, _) => parts.join("\n"),
        (true, false) => subtype.to_string(),
        (true, true) => "claude reported an error".to_string(),
    })
}

/// The notice for an `init` line in which agent-cli's server is missing or not
/// connected; `None` for every other line.
pub(super) fn server_notice(v: &Value) -> Option<String> {
    let field = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    if field(v, "type")? != "system" || field(v, "subtype")? != "init" {
        return None;
    }
    let servers = v.get("mcp_servers")?.as_array()?;
    let status = servers
        .iter()
        .find(|s| field(s, "name").as_deref() == Some(MCP_SERVER))
        .map(|s| field(s, "status").unwrap_or_else(|| "unknown".into()));
    let state = match status.as_deref() {
        Some("connected") => return None,
        Some(status) => format!("its state is \"{status}\""),
        None => "Claude Code has left it out".to_string(),
    };
    Some(format!(
        "[provider.claude-cli] agent_tools: Claude Code is not connected to agent-cli's own \
         server ({state}); the turn goes on without agent-cli's tools"
    ))
}

/// Whether `text` says that the session named by `--resume` does not exist.
pub(super) fn is_lost_session(text: &str) -> bool {
    text.contains("No conversation found")
}

fn blocks(v: &Value) -> &[Value] {
    v.get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}

fn excerpt(s: &str) -> String {
    s.chars().take(200).collect()
}
