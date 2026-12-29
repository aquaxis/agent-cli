//! Hybrid history-window management (opt-in `[history]`).
//!
//! Pure helpers used by the agent loop: a cheap token estimate, selection of
//! the "old" span eligible for compaction, and transcript rendering for the
//! summarization request. The actual provider summarization call and the
//! splice/drop mutation live in `agent/compaction.rs`; everything here is
//! side-effect free and unit-tested.

use crate::ai::Message;

/// Per-message estimate: the content's characters, weighted CJK-heavy
/// (CJK codepoints tokenize at roughly one token per ~1.5 characters, Latin
/// text at ~4, so a weighted character count ÷ 4 stays close on both sides of
/// the mix), plus the hidden fields a request also carries: an assistant's
/// `tool_calls` argument JSON and its `reasoning_content` (DeepSeek thinking
/// mode echoes them back — omitting them from the estimate let a
/// JSON-heavy/CJK history blow far past the configured budget before the
/// estimate said anything).
fn message_weighted_chars(m: &Message) -> usize {
    let mut chars = match m {
        Message::System { content } | Message::User { content } => weighted_chars(content),
        Message::Assistant {
            content,
            tool_calls,
            reasoning_content,
        } => {
            let extra: usize = tool_calls
                .iter()
                .map(|c| {
                    let mut n = c.arguments.to_string().chars().count();
                    n += c.name.len();
                    n += c.id.len();
                    n
                })
                .sum();
            let reasoning = reasoning_content
                .as_deref()
                .map(weighted_chars)
                .unwrap_or(0);
            weighted_chars(content) + extra + reasoning
        }
        Message::ToolResult { content, .. } => weighted_chars(content),
    };
    // Tool-call envelopes (the "tool_use_id"/name scaffolding the wire adds
    // per result) are invisible to the content-only estimate; a small
    // per-message constant keeps the sum close to the real prompt.
    chars += 16;
    chars
}

fn weighted_chars(s: &str) -> usize {
    // CJK wide characters ≈ 1 token per 1–1.5 chars; a single token spans
    // ~4 "narrow" chars. Counting every wide char as 3 narrow ones keeps the
    // estimate ≥ the real token count for the CJK-heavy histories (the
    // budget must not be exceeded, so over-estimating CJK is the safe side),
    // while narrow text divides by 4 exactly as before.
    s.chars().map(|c| if is_wide(c) { 3 } else { 1 }).sum()
}

/// Whether `c` renders wide (CJK ideographs, kana, hangul, fullwidth forms,
/// CJK punctuation) — the ranges that tokenize near one token per character.
fn is_wide(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x115F   // Hangul Jamo
        | 0x2E80..=0x303E // CJK Radicals, Kangxi, CJK Symbols and Punctuation
        | 0x3041..=0x33FF // Hiragana, Katakana, CJK compat
        | 0x3400..=0x4DBF // CJK Ext A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xA000..=0xA4CF // Yi
        | 0xAC00..=0xD7A3 // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0xFE30..=0xFE4F // CJK Compatibility Forms
        | 0xFF00..=0xFF60 // Fullwidth Forms
        | 0xFFE0..=0xFFE6
        | 0x20000..=0x2FA1F // CJK Ext B..F
    )
}

/// Rough token estimate over all messages' payload — contents, tool-call
/// argument JSON, reasoning content — with CJK-heavy weighting, all divided
/// by 4. Deliberately tokenizer-free to avoid a heavy dependency; the estimate
/// must err **over** the real token count (an under-estimate lets the real
/// request exceed the provider's context window and die with
/// "prompt too long", so the weighting rounds up where it can).
pub fn estimate_tokens(messages: &[Message]) -> usize {
    let chars: usize = messages.iter().map(message_weighted_chars).sum();
    chars / 4
}

/// Lead of the `System` message an earlier compaction left in place of the
/// span it summarized.
pub const SUMMARY_LEAD: &str = "[Summary of ";

/// Whether `m` is a summary an earlier compaction spliced in.
fn is_summary(m: &Message) -> bool {
    matches!(m, Message::System { content } if content.starts_with(SUMMARY_LEAD))
}

/// Index range `[start, end)` of messages eligible for compaction: everything
/// after the leading `System` prefix (the persona and its instructions) and
/// before the last `keep_recent_turns` messages. `None` when nothing qualifies
/// (too short / all system / all recent).
///
/// A summary an earlier compaction spliced in is a `System` message too, but
/// it is history, not the persona: it is eligible again. Were it held as part
/// of the protected prefix, every compaction would add one more summary that
/// no later compaction could fold or drop, and a long session's prefix would
/// grow until the request no longer fits the provider's context window.
pub fn old_span(messages: &[Message], keep_recent_turns: usize) -> Option<std::ops::Range<usize>> {
    let start = messages
        .iter()
        .position(|m| !matches!(m, Message::System { .. }) || is_summary(m))
        .unwrap_or(messages.len());
    let total = messages.len();
    if total <= start {
        return None;
    }
    let recent = keep_recent_turns.min(total - start);
    let mut end = total - recent;
    // Never let the kept (un-summarized) tail begin with a `ToolResult`:
    // splitting an `Assistant { tool_calls }` from its following tool
    // result(s) would leave an orphan `tool` message with no qualifying
    // predecessor, which OpenAI-shaped providers (DeepSeek via opencode)
    // reject with HTTP 400. Pull the boundary back so the whole
    // assistant/tool-result group stays together in the kept tail (and is
    // not what gets collapsed into the summary).
    while end > start && end < total && matches!(messages[end], Message::ToolResult { .. }) {
        end -= 1;
    }
    if end > start {
        Some(start..end)
    } else {
        None
    }
}

/// Render a message slice as a plain transcript for the summarization prompt.
pub fn render_transcript(messages: &[Message]) -> String {
    let mut s = String::new();
    for m in messages {
        let (tag, c) = match m {
            Message::System { content } => ("System", content),
            Message::User { content } => ("User", content),
            Message::Assistant { content, .. } => ("Assistant", content),
            Message::ToolResult { content, .. } => ("ToolResult", content),
        };
        s.push_str(tag);
        s.push_str(": ");
        s.push_str(c);
        s.push_str("\n\n");
    }
    s.trim_end().to_string()
}

/// Truncate **oversized `ToolResult` contents inside the kept window** — the
/// compact path's step for a kept tail that is too long by itself.
/// Summarization and the drop loop can only touch the old span; the kept tail
/// (the most recent turns) is preserved verbatim by the contract, so one
/// enormous tool result sitting in it —
/// pages of a beat log, a build dump — was previously unremovable and drove
/// the real request past the provider's context window ("prompt too long").
///
/// For every `ToolResult` in the kept window whose **weighted** size exceeds
/// `budget_chars`, the content is cut to at most that many weighted-width
/// characters, keeping the head (where the tool begins its answer) and
/// appending a marker naming what was cut. A truncation the model cannot
/// notice is not a truncation, so the marker is explicit. Returns the number
/// of results truncated. Contents already within the budget are untouched,
/// and non-tool messages never are.
pub fn truncate_tail_tool_results(
    messages: &mut [Message],
    keep_recent_turns: usize,
    budget_chars: usize,
) -> usize {
    let total = messages.len();
    // The kept window: the last `keep_recent_turns` messages (never more
    // than the message count). A message that is both inside the kept
    // window AND a ToolResult is the rescue target — the old span's results
    // belong to the summarizer/drop path, not this one.
    let window_start = total.saturating_sub(keep_recent_turns);
    let mut truncated = 0usize;
    for m in &mut messages[window_start..] {
        if let Message::ToolResult {
            tool_use_id: _,
            content,
            is_error: _,
        } = m
        {
            let measured = weighted_chars(content);
            if measured <= budget_chars {
                continue;
            }
            // Cut by weighted width, so the kept head has the same share of
            // the budget whichever script the content is in.
            let mut kept_units = 0usize;
            let mut cut_at = content.len();
            for (idx, c) in content.char_indices() {
                if kept_units > budget_chars {
                    cut_at = idx;
                    break;
                }
                kept_units += if is_wide(c) { 3 } else { 1 };
            }
            let dropped = content.chars().count() - content[..cut_at].chars().count();
            let marker = format!("\n… [truncated {dropped} characters by history compaction]");
            *content = content[..cut_at].to_string() + &marker;
            truncated += 1;
        }
    }
    truncated
}

/// Weight of `text` in estimated tokens; see [`estimate_tokens`].
pub fn text_tokens(text: &str) -> usize {
    weighted_chars(text).div_ceil(4)
}

/// `text` without its middle, if it weighs more than `tokens`: what a text is
/// about stands at its start, and what came of it at its end.
pub fn cut_middle(text: &str, tokens: usize) -> Option<String> {
    if text_tokens(text) <= tokens {
        return None;
    }
    let half = tokens.saturating_mul(4) / 2;
    let fits = |chars: &mut dyn Iterator<Item = char>| {
        let mut weight = 0;
        chars
            .take_while(|c| {
                weight += if is_wide(*c) { 3 } else { 1 };
                weight <= half
            })
            .map(char::len_utf8)
            .sum::<usize>()
    };
    let head = fits(&mut text.chars());
    let tail = text.len() - fits(&mut text.chars().rev());
    let dropped = text[head..tail].chars().count();
    Some(format!(
        "{}\n… [{dropped} characters left out] …\n{}",
        &text[..head],
        &text[tail..]
    ))
}

#[cfg(test)]
#[path = "../tests/unit/history.rs"]
mod tests;
