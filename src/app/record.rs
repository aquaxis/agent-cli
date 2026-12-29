//! What the main agent remembers of the conversation: the prompts it assigned,
//! the answers it reported and the notes in between. It is what lets a
//! sub-agent know of the parts it had no hand in.

use crate::history::{cut_middle, text_tokens};
use crate::ipc::TurnOutcome;

/// What the tags around an entry weigh, in estimated tokens.
const ENTRY_OVERHEAD: usize = 25;

#[derive(Debug, Clone)]
enum Kind {
    Prompt {
        job: u64,
    },
    Answer {
        job: u64,
        by: String,
        result: String,
    },
    Note,
}

#[derive(Debug, Clone)]
struct Entry {
    seq: u64,
    /// The sub-agent whose own history has it.
    sub: Option<u32>,
    kind: Kind,
    text: String,
    /// Too old to be passed on; only counted.
    left_out: bool,
}

/// The conversation so far. Entries have rising numbers, so that "what a
/// sub-agent has not seen" is everything after a number.
#[derive(Debug)]
pub(super) struct Record {
    entries: Vec<Entry>,
    last_seq: u64,
    /// How much of it may be passed on with one prompt, in estimated tokens.
    limit: usize,
}

impl Record {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            entries: Vec::new(),
            last_seq: 0,
            limit,
        }
    }

    /// `sub` has been given the prompt `job`.
    pub(super) fn prompt(&mut self, job: u64, sub: u32, text: &str) {
        self.push(Some(sub), Kind::Prompt { job }, text);
    }

    /// The prompt `job` has ended; `by` is the sub-agent's name.
    pub(super) fn answer(
        &mut self,
        job: u64,
        sub: u32,
        by: &str,
        outcome: &TurnOutcome,
        text: &str,
    ) {
        let (result, text) = match outcome {
            TurnOutcome::Answered => ("answered", text.to_string()),
            TurnOutcome::Failed { message } => ("failed", format!("error: {message}\n{text}")),
            TurnOutcome::Cancelled => ("cancelled", text.to_string()),
        };
        let kind = Kind::Answer {
            job,
            by: by.to_string(),
            result: result.to_string(),
        };
        self.push(Some(sub), kind, &text);
    }

    /// Something that belongs to the conversation without being either.
    pub(super) fn note(&mut self, text: &str) {
        self.push(None, Kind::Note, text);
    }

    fn push(&mut self, sub: Option<u32>, kind: Kind, text: &str) {
        self.last_seq += 1;
        self.entries.push(Entry {
            seq: self.last_seq,
            sub,
            kind,
            text: cut_middle(text, self.limit / 2).unwrap_or_else(|| text.to_string()),
            left_out: false,
        });
        // What does not fit now never will: the text can go.
        let mut total = 0;
        let mut full = false;
        for entry in self.entries.iter_mut().rev() {
            total += text_tokens(&entry.text) + ENTRY_OVERHEAD;
            full |= total > self.limit;
            if entry.left_out {
                break;
            }
            if full {
                entry.left_out = true;
                entry.text = String::new();
            }
        }
    }

    /// Number of the latest entry: what a sub-agent has seen that is told
    /// everything there is.
    pub(super) fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// Forget everything; the number of entries that were there.
    pub(super) fn clear(&mut self) -> usize {
        std::mem::take(&mut self.entries).len()
    }

    /// `prompt` as `sub` is to get it: with the part of the conversation it
    /// does not know in front, or alone if there is none.
    ///
    /// It is one message and not several, because a backend may send no more
    /// than the last one.
    pub(super) fn message(&self, sub: u32, seen: u64, prompt: &str) -> String {
        let unseen: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|e| e.seq > seen && e.sub != Some(sub))
            .collect();
        if unseen.is_empty() {
            return prompt.to_string();
        }
        let mut out = String::from(
            "<conversation_so_far note=\"context only; this work is done or in other hands\">\n",
        );
        let left_out = unseen.iter().filter(|e| e.left_out).count();
        if left_out > 0 {
            let entries = if left_out == 1 { "entry" } else { "entries" };
            out.push_str(&format!("[{left_out} earlier {entries} left out]\n"));
        }
        for entry in unseen.into_iter().filter(|e| !e.left_out) {
            let (open, close) = match &entry.kind {
                Kind::Prompt { job } if self.is_answered(*job) => {
                    (format!("<prompt n=\"{job}\">"), "</prompt>")
                }
                Kind::Prompt { job } => (
                    format!("<prompt n=\"{job}\" state=\"in progress, no answer yet\">"),
                    "</prompt>",
                ),
                Kind::Answer { job, by, result } => (
                    format!("<answer n=\"{job}\" by={by:?} result=\"{result}\">"),
                    "</answer>",
                ),
                Kind::Note => ("<note>".to_string(), "</note>"),
            };
            // An answer that quotes the closing tag must not end the block:
            // what follows it would read as the user's own words.
            let text = entry
                .text
                .trim_end()
                .replace("</conversation_so_far", "<\\/conversation_so_far");
            out.push_str(&format!("{open}{text}{close}\n"));
        }
        out.push_str("</conversation_so_far>\n\n");
        out.push_str(prompt);
        out
    }

    fn is_answered(&self, job: u64) -> bool {
        self.entries
            .iter()
            .any(|e| matches!(e.kind, Kind::Answer { job: of, .. } if of == job))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/app/record.rs"]
mod tests;
