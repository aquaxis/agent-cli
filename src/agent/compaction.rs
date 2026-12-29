//! Keeping the history within `[history] max_context_tokens`.

use futures::stream::StreamExt;
use tokio::sync::mpsc;

use super::{Agent, AgentEvent};
use crate::ai::{Message, ProviderEvent};

impl Agent {
    /// Hybrid history-window management (opt-in `[history]`). When the
    /// estimated context exceeds `max_context_tokens`, summarize the old span
    /// via the LLM into one system message. Best-effort: any summarization
    /// failure degrades to dropping the oldest old-span messages and never
    /// fails the turn. A summary that was cut off counts as failed: it would
    /// replace the whole span, also the part it did not get to, while dropping
    /// takes only the oldest messages. What happens when the history is still
    /// over budget with the summary: see [`Self::replace_with_summary`]. The
    /// leading system/persona prefix is always preserved verbatim, and so are
    /// the most recent `keep_recent_turns` unless they are over the budget
    /// without the old span; see [`Self::truncate_kept_tail`].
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

        let (summarized, dropped, truncated) = if summary.is_empty() {
            let dropped = self.drop_oldest(max, keep);
            (0, dropped, self.truncate_kept_tail(max, keep))
        } else {
            let (used, truncated) = self.replace_with_summary(span, &summary, max, keep);
            let (summarized, dropped) = if used { (n_old, 0) } else { (0, n_old) };
            (summarized, dropped, truncated)
        };
        let notices = [
            (summarized > 0).then(|| format!("{summarized} message(s) summarized")),
            (dropped > 0).then(|| format!("{dropped} oldest message(s) dropped")),
            truncated.then(|| "oversized tool result(s) in the kept window truncated".to_string()),
        ];
        for what in notices.into_iter().flatten() {
            let _ = event_tx
                .send(AgentEvent::Info {
                    message: format!("history compacted: {what}"),
                })
                .await;
        }
    }

    /// Put `summary` in the place of the old messages in `span`. If the rest of
    /// the history is over `max` by itself, its oversized tool results are cut
    /// first; only if the history is too long even then is the summary left
    /// out, and the old messages are lost. Returns whether the summary is used
    /// and whether tool results were cut.
    fn replace_with_summary(
        &mut self,
        span: std::ops::Range<usize>,
        summary: &str,
        max: usize,
        keep: usize,
    ) -> (bool, bool) {
        let (at, n_old) = (span.start, span.len());
        self.history.drain(span);
        let truncated = self.truncate_kept_tail(max, keep);
        let replacement = Message::System {
            content: format!(
                "{}{n_old} earlier message(s)]\n{summary}",
                crate::history::SUMMARY_LEAD
            ),
        };
        self.history.insert(at, replacement);
        let fits = crate::history::estimate_tokens(&self.history) <= max;
        if !fits {
            self.history.remove(at);
        }
        (fits, truncated)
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
        let summary = summary.unwrap_or_else(|why| {
            tracing::warn!("the summary of the history is not used: {why}");
            String::new()
        });
        Some(summary.trim().to_string())
    }

    /// Send the request for the summary and collect its text. A request that
    /// was refused and an answer that failed or was cut off give the reason.
    pub(super) async fn request_summary(&self, summ_msgs: &[Message]) -> Result<String, String> {
        let mut stream = self
            .provider
            .complete_stream(summ_msgs, &[])
            .await
            .map_err(|e| e.to_string())?;
        let mut summary = String::new();
        let mut cut_off = None;
        while let Some(ev) = stream.next().await {
            match ev {
                ProviderEvent::Text { delta } => summary.push_str(&delta),
                ProviderEvent::CutOff { message } => cut_off = Some(message),
                ProviderEvent::Error { message } => return Err(message),
                ProviderEvent::Done => return cut_off.map_or(Ok(summary), Err),
                _ => {}
            }
        }
        Err(cut_off.unwrap_or_else(|| "the stream ended early".to_string()))
    }

    /// While the history is over `max`, drop the oldest eligible messages one
    /// at a time. Returns how many.
    fn drop_oldest(&mut self, max: usize, keep: usize) -> usize {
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
        dropped
    }

    /// The kept tail itself over the budget, with the old span gone — a single huge
    /// ToolResult (a full debug log one tool call returned) can exceed the
    /// provider's whole context window on its own, and neither the
    /// summarize nor the drop may touch the tail (the
    /// keep_recent_turns contract). Truncate that one message's content to
    /// fit the remainder of the budget: the turn then fits, the tool result
    /// is still present (its head), and nothing else moves. Applies only
    /// when `[history] enabled` — this whole pass is opt-in. Returns whether
    /// anything was cut.
    fn truncate_kept_tail(&mut self, max: usize, keep: usize) -> bool {
        let before = crate::history::estimate_tokens(&self.history);
        if before <= max {
            return false;
        }
        // A single result may consume at most half of the configured
        // token budget: half of the tokens, in weighted characters
        // (tokens ≈ weighted chars / 4 — the same rule the counting
        // walks). `saturating_mul` keeps an extreme `max_context_tokens`
        // from wrapping. A result over the cutoff is cut, a result at
        // or under it is left alone.
        let budget_chars = max.saturating_mul(4) / 2;
        crate::history::truncate_tail_tool_results(&mut self.history, keep, budget_chars);
        crate::history::estimate_tokens(&self.history) < before
    }
}
