//! The input history: the file it is kept in and the lines in memory.

use super::*;

pub(super) const HISTORY_LIMIT: usize = 200;

pub(super) fn load_history(path: &Path) -> Vec<String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let mut lines: Vec<String> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.to_string())
        .collect();
    let len = lines.len();
    if len > HISTORY_LIMIT {
        lines.drain(..len - HISTORY_LIMIT);
    }
    lines
}

pub(super) fn append_history(path: &Path, line: &str, last_line: Option<&str>) {
    // Skip consecutive duplicate (bash HISTCONTROL=ignoredups behaviour)
    if let Some(last) = last_line {
        if last == line {
            return;
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

/// Push a line into in-memory history (with dedup and limit) and persist it.
pub(super) async fn push_history(state: &Arc<ReplState>, line: &str) {
    let last_line = state.history.read().await.last().cloned();
    append_history(&state.history_path, line, last_line.as_deref());
    let mut h = state.history.write().await;
    if h.last().map(|l| l.as_str()) != Some(line) {
        h.push(line.to_string());
        let len = h.len();
        if len > HISTORY_LIMIT {
            h.drain(..len - HISTORY_LIMIT);
        }
    }
}

/// Remove consecutive duplicate entries from a history slice, preserving order.
/// Non-consecutive duplicates are kept (e.g., ["a", "b", "a"] stays as-is).
pub(super) fn dedup_consecutive(history: &[String]) -> Vec<String> {
    let mut result = Vec::with_capacity(history.len());
    for entry in history {
        if result.last().map(|l: &String| l.as_str()) != Some(entry.as_str()) {
            result.push(entry.clone());
        }
    }
    result
}
