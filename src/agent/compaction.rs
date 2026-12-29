//! Keeping the history within `[history] max_context_tokens`.

use futures::stream::StreamExt;
use tokio::sync::mpsc;

use super::{Agent, AgentEvent};
use crate::ai::{Message, ProviderEvent};

impl Agent {
    /// Hybrid history-window management (opt-in `[history]`). When the
    /// estimated context exceeds `max_context_tokens`, summarize the old span
    /// via the LLM into one system message; if still over budget, drop the
    /// oldest old-span messages. Best-effort: any summarization failure
    /// degrades to drop-only and never fails the turn. A summary that was cut
    /// off counts as failed: it would replace the whole span, also the part it
    /// did not get to, while dropping takes only the oldest messages. The leading
    /// system/persona prefix and the most recent `keep_recent_turns` are
    /// always preserved verbatim.
    ///
    /// A cancellation does not wait for the summary; the history
    /// is then left as it was.
    pub(super) async fn maybe_compact_history(&mut self, event_tx: &mpsc::Sender<AgentEvent>) {
        let max = self.config.history.max_context_tokens;
        let keep = self.config.history.keep_recent_turns;
        if crate::history::estimate_tokens(&self.history) <= max {
            return;
        }
        let span = match crate::history::old_span(&self.history, keep) {
            Some(s) if s.start < s.end => s,
            _ => return,
        };

        // Rendered to a text of its own so the provider call does not borrow the history.
        let transcript = crate::history::render_transcript(&self.history[span.clone()]);
        let n_old = span.len();
        let Some(summary) = self.summarize(&transcript).await else {
            return;
        };

        if !summary.is_empty() {
            let replacement = Message::System {
                content: format!(
                    "{}{n_old} earlier message(s)]\n{summary}",
                    crate::history::SUMMARY_LEAD
                ),
            };
            self.history
                .splice(span.clone(), std::iter::once(replacement));
            let _ = event_tx
                .send(AgentEvent::Info {
                    message: format!("history compacted: {n_old} message(s) summarized"),
                })
                .await;
        }

        self.drop_oldest(max, keep, event_tx).await;
        self.truncate_kept_tail(max, keep, event_tx).await;
    }

    /// The summary of `transcript`, empty when there is none to use; `None`
    /// when the turn was cancelled meanwhile.
    async fn summarize(&self, transcript: &str) -> Option<String> {
        let summ_msgs = vec![
            Message::System {
                content: "You are a summarizer. Condense the conversation excerpt into a \
                          compact summary that preserves facts, decisions, file paths, \
                          identifiers, and open tasks. Output only the summary."
                    .to_string(),
            },
            Message::User {
                content: format!("Summarize this earlier conversation excerpt:\n\n{transcript}"),
            },
        ];
        let interruptible = self.provider.turn_can_move();
        let summary = tokio::select! {
            biased;
            _ = self.cancel.cancelled(), if interruptible => return None,
            summary = self.request_summary(&summ_msgs) => summary,
        };
        Some(summary.trim().to_string())
    }

    /// Send the request for the summary and collect its text. An answer that
    /// failed or was cut off gives an empty text.
    async fn request_summary(&self, summ_msgs: &[Message]) -> String {
        let mut summary = String::new();
        let mut failure = None;
        let mut complete = false;
        if let Ok(mut stream) = self.provider.complete_stream(summ_msgs, &[]).await {
            while let Some(ev) = stream.next().await {
                match ev {
                    ProviderEvent::Text { delta } => summary.push_str(&delta),
                    ProviderEvent::CutOff { message } => failure = Some(message),
                    ProviderEvent::Error { message } => {
                        failure = Some(message);
                        break;
                    }
                    ProviderEvent::Done => {
                        complete = true;
                        break;
                    }
                    _ => {}
                }
            }
            if !complete {
                failure.get_or_insert("the stream ended early".to_string());
            }
        }
        if let Some(why) = failure {
            tracing::warn!("the summary of the history is not used: {why}");
            summary.clear();
        }
        summary
    }

    /// While the history is over `max`, drop the oldest eligible messages one
    /// at a time.
    async fn drop_oldest(&mut self, max: usize, keep: usize, event_tx: &mpsc::Sender<AgentEvent>) {
        let mut dropped = 0usize;
        while crate::history::estimate_tokens(&self.history) > max {
            match crate::history::old_span(&self.history, keep) {
                Some(s) if s.start < s.end => {
                    self.history.remove(s.start);
                    dropped += 1;
                }
                _ => break,
            }
        }
        if dropped > 0 {
            let _ = event_tx
                .send(AgentEvent::Info {
                    message: format!("history compacted: {dropped} oldest message(s) dropped"),
                })
                .await;
        }
    }

    /// Last resort: the kept tail itself over the budget — a single huge
    /// ToolResult (a full debug log one tool call returned) can exceed the
    /// provider's whole context window on its own, and neither the
    /// summarize nor the drop may touch the tail (the
    /// keep_recent_turns contract). Truncate that one message's content to
    /// fit the remainder of the budget: the turn then fits, the tool result
    /// is still present (its head), and nothing else moves. Applies only
    /// when `[history] enabled` — this whole pass is opt-in.
    async fn truncate_kept_tail(
        &mut self,
        max: usize,
        keep: usize,
        event_tx: &mpsc::Sender<AgentEvent>,
    ) {
        if crate::history::estimate_tokens(&self.history) > max {
            // A single result may consume at most half of the configured
            // token budget: half of the tokens, in weighted characters
            // (tokens ≈ weighted chars / 4 — the same rule the counting
            // walks). `saturating_mul` keeps an extreme `max_context_tokens`
            // from wrapping. A result over the cutoff is cut, a result at
            // or under it is left alone.
            let budget_chars = max.saturating_mul(4) / 2;
            let before = crate::history::estimate_tokens(&self.history);
            crate::history::truncate_tail_tool_results(&mut self.history, keep, budget_chars);
            if crate::history::estimate_tokens(&self.history) < before {
                let _ = event_tx
                    .send(AgentEvent::Info {
                        message:
                            "history compacted: oversized tool result(s) in the kept window truncated"
                                .to_string(),
                    })
                    .await;
            }
        }
    }
}
