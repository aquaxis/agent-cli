//! Line ends between the messages of one turn.

/// The output of one turn, as far as its line ends matter: codex can send
/// several messages in a turn, and shown one after the other they would run
/// together. The text of a message is passed on as it is.
pub(super) struct Spacing {
    /// The message the last text belonged to.
    item: Option<String>,
    /// A blank line is due before the next text that is more than line feeds.
    due: bool,
    /// Line feeds the output ends with; the beginning counts as a line's start.
    feeds: usize,
}

impl Spacing {
    pub(super) fn new() -> Self {
        Self {
            item: None,
            due: false,
            feeds: 1,
        }
    }

    /// Text of the message `item`, with what is missing of the blank line that
    /// separates it from the message before.
    pub(super) fn text(&mut self, item: &str, delta: String) -> String {
        if delta.is_empty() {
            return delta;
        }
        if self.item.as_deref() != Some(item) {
            self.due = self.item.is_some();
            self.item = Some(item.to_string());
        }
        let leading = delta.len() - delta.trim_start_matches('\n').len();
        if leading == delta.len() {
            self.feeds += leading;
            return delta;
        }
        let missing = if std::mem::take(&mut self.due) {
            2usize.saturating_sub(self.feeds + leading)
        } else {
            0
        };
        self.feeds = delta.len() - delta.trim_end_matches('\n').len();
        if missing == 0 {
            delta
        } else {
            format!("{}{delta}", "\n".repeat(missing))
        }
    }

    /// A line of agent-cli's own, on a line of its own.
    pub(super) fn line(&mut self, line: &str) -> String {
        let lead = if self.feeds == 0 { "\n" } else { "" };
        self.feeds = 1;
        format!("{lead}{line}\n")
    }
}
