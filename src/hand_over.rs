//! Moving a running turn to a sub-agent (`/background`): what the input loop
//! and the agent task share, and the text the sub-agent starts from.
//!
//! The loop starts a spare sub-agent and leaves a [`HandOverRequest`] in the
//! [`HandOverSlot`]. The agent takes it at a point where nothing is half done
//! and sends the work over; what became of it goes back as [`HandOverNews`].
//! Whoever holds the sub-agent holds it as a [`SpareAgent`], which stops the
//! process when it is dropped unused, so no path can leave one behind.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{oneshot, Notify};

use crate::ai::Message;
use crate::id::AgentId;
use crate::ipc::registry::{pid_alive, RegistryEntry};

/// How long the sub-agent has to confirm that it took the work.
pub const DELIVERY_LIMIT: Duration = Duration::from_secs(10);

/// How long a sub-agent that was asked to end may take before it is killed. A
/// little more than the time a headless agent gives its own running turn.
pub const END_LIMIT: Duration = Duration::from_secs(12);
/// How long the process may take to disappear after that.
const KILL_LIMIT: Duration = Duration::from_secs(2);

/// A sub-agent that has no work yet. Dropping it asks the process to end.
#[derive(Debug)]
pub struct SpareAgent {
    entry: RegistryEntry,
    armed: bool,
}

impl SpareAgent {
    pub fn new(entry: RegistryEntry) -> Self {
        Self { entry, armed: true }
    }

    pub fn entry(&self) -> &RegistryEntry {
        &self.entry
    }

    /// `name (id)`, for messages.
    pub fn label(&self) -> String {
        match &self.entry.name {
            Some(name) => format!("{name} ({})", self.entry.id),
            None => self.entry.id.to_string(),
        }
    }

    /// It has work now: it ends by itself when that is done.
    pub fn keep(mut self) {
        self.armed = false;
    }

    /// End the process and wait until it is gone. `false` means it is still
    /// there after everything that could be tried.
    pub async fn end(&mut self) -> bool {
        self.end_within(END_LIMIT).await
    }

    /// [`end`](Self::end) with `limit` for the orderly exit before it is killed.
    pub async fn end_within(&mut self, limit: Duration) -> bool {
        if !end_process(self.entry.pid, limit).await {
            return false;
        }
        self.armed = false;
        true
    }
}

/// Ask the process of a sub-agent to end, kill it if it has not within `limit`,
/// and wait until it is gone. `false` means it is still there.
pub async fn end_process(pid: u32, limit: Duration) -> bool {
    signal(pid, libc::SIGTERM);
    if gone_within(pid, limit).await {
        return true;
    }
    signal(pid, libc::SIGKILL);
    gone_within(pid, KILL_LIMIT).await
}

async fn gone_within(pid: u32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while pid_alive(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

fn signal(pid: u32, signal: libc::c_int) {
    if pid_alive(pid) {
        // Safety: plain kill(2) on the pid the sub-agent reported.
        unsafe {
            libc::kill(pid as libc::pid_t, signal);
        }
    }
}

impl Drop for SpareAgent {
    fn drop(&mut self) {
        // A live agent has its socket; without it the process is on its way
        // out already, and its pid may soon be another's.
        if self.armed && self.entry.socket.exists() {
            signal(self.entry.pid, libc::SIGTERM);
        }
    }
}

/// The user's wish to move turn `turn` to `child`.
#[derive(Debug)]
pub struct HandOverRequest {
    /// Number of the turn, counted as the agent counts the user's prompts.
    pub turn: usize,
    pub child: SpareAgent,
    /// The system prompt the sub-agent runs under, when it is known: the
    /// parent's own is then sent along only if it differs.
    pub child_prompt: Option<String>,
    pub news: oneshot::Sender<HandOverNews>,
}

/// What became of a request the agent took.
#[derive(Debug)]
pub enum HandOverNews {
    /// The sub-agent has the work.
    Moved { child: String },
    /// The work stayed here; the sub-agent has to be stopped.
    Unused { child: Box<SpareAgent>, why: String },
    /// The work stayed here or was given up, and the agent has said so and
    /// dealt with the sub-agent itself.
    Settled,
}

/// Where the request waits for the agent. At most one at a time.
#[derive(Debug, Default)]
pub struct HandOverSlot {
    request: Mutex<Option<HandOverRequest>>,
    notify: Notify,
}

impl HandOverSlot {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<HandOverRequest>> {
        self.request.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn offer(&self, request: HandOverRequest) {
        *self.lock() = Some(request);
        self.notify.notify_waiters();
    }

    /// Take the request back, unless the agent has it already.
    pub fn withdraw(&self) -> Option<HandOverRequest> {
        self.lock().take()
    }

    /// The agent's side: the request, if there is one for this turn.
    pub fn take(&self, turn: usize) -> Option<HandOverRequest> {
        let mut slot = self.lock();
        if slot.as_ref().is_some_and(|r| r.turn == turn) {
            slot.take()
        } else {
            None
        }
    }

    /// Resolve once there is a request for `turn`. Leaves it in place, so a
    /// `select!` that drops this future loses nothing.
    pub async fn offered(&self, turn: usize) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Registered before the look, so an offer in between is seen.
            notified.as_mut().enable();
            if self.lock().as_ref().is_some_and(|r| r.turn == turn) {
                return;
            }
            notified.await;
        }
    }
}

/// The state of the work at the moment it moves.
pub struct Continuation<'a> {
    pub parent: &'a AgentId,
    pub history: &'a [Message],
    /// The sub-agent's own system prompt, if known.
    pub child_prompt: Option<&'a str>,
    /// Calls the model asked for that were never started.
    pub not_run: &'a [(String, String, Value)],
}

/// The prompt the sub-agent starts from: the conversation with every tool call
/// and result, the request being worked on, how far it got, and what to do.
pub fn continuation_prompt(c: &Continuation<'_>) -> String {
    let request_at = c
        .history
        .iter()
        .rposition(|m| matches!(m, Message::User { .. }));
    let mut out = format!(
        "You are taking over a running task from another agent, {parent}. It has stopped working \
         on it; you continue from the state below, in the same working directory. No user is \
         present in this session.\n\n\
         How to proceed:\n\
         - Continue the current request until it is done.\n\
         - Do not repeat finished tool calls. Their results are below and their effects are \
         already in place.\n\
         - Calls listed as not run were never started. Decide again whether they are needed.\n\
         - When you are done, or cannot go on, report the final result once with the send_to \
         tool: peer=\"{parent}\", delivery=\"report\". That report is the only thing the other \
         agent gets; text you merely answer with reaches nobody.\n\n\
         <conversation>\n",
        parent = c.parent
    );
    for (i, message) in c.history.iter().enumerate() {
        match message {
            // The first one is the system prompt; later ones are summaries.
            Message::System { content } if i == 0 && c.child_prompt == Some(content.as_str()) => {}
            Message::System { content } => block(&mut out, "system", content),
            Message::User { content } => block(&mut out, "user", content),
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                if !content.is_empty() {
                    block(&mut out, "assistant", content);
                }
                for call in tool_calls {
                    block(
                        &mut out,
                        &format!("tool_call id={:?} name={:?}", call.id, call.name),
                        &call.arguments.to_string(),
                    );
                }
            }
            Message::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let status = if *is_error { "failed" } else { "ok" };
                block(
                    &mut out,
                    &format!("tool_result id={tool_use_id:?} status={status:?}"),
                    content,
                );
            }
        }
    }
    out.push_str("</conversation>\n\n");
    if let Some(Message::User { content }) = request_at.map(|at| &c.history[at]) {
        block(&mut out, "current_request", content);
        out.push('\n');
    }

    out.push_str("State of the current request:\n");
    let this_turn = &c.history[request_at.map_or(0, |at| at + 1)..];
    let mut finished = 0;
    for message in this_turn {
        let Message::Assistant { tool_calls, .. } = message else {
            continue;
        };
        for call in tool_calls {
            let result = this_turn.iter().find_map(|m| match m {
                Message::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } if *tool_use_id == call.id => Some(*is_error),
                _ => None,
            });
            if let Some(is_error) = result {
                finished += 1;
                let how = if is_error {
                    "finished, failed"
                } else {
                    "finished"
                };
                out.push_str(&format!("- {how}: {} (id {})\n", call.name, call.id));
            }
        }
    }
    if finished == 0 {
        out.push_str("- no tool call has finished yet\n");
    }
    for (id, name, args) in c.not_run {
        out.push_str(&format!("- not run: {name} (id {id}) {args}\n"));
    }
    out.push_str("- if an answer was being written, its unfinished text has been discarded\n");
    out
}

fn block(out: &mut String, tag: &str, content: &str) {
    let name = tag.split(' ').next().unwrap_or(tag);
    out.push_str(&format!("<{tag}>\n{content}\n</{name}>\n"));
}

/// What the parent's own history says about work that moved, so that the
/// parent does not do it again.
pub fn moved_note(child: &str) -> String {
    format!(
        "[This request was moved to the sub-agent {child} at the user's wish. It continues the \
         work and reports its result here. I am not working on it any more and will not redo it.]"
    )
}

/// The same for a sub-agent that may or may not have received the work and
/// could not be stopped.
pub fn uncertain_note(child: &str) -> String {
    format!(
        "[This request was sent to the sub-agent {child}, which did not confirm it and could not \
         be stopped. It may still be working on it, so I stopped here to keep the work from being \
         done twice.]"
    )
}

/// Result recorded for a call that was not run here because the work moved.
pub fn not_run_output(child: &str) -> String {
    format!("not run here: the work moved to the sub-agent {child}")
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::path::Path;

    /// A process this test process is not the parent of, so that ending it
    /// makes its pid disappear instead of leaving a zombie.
    pub(crate) fn stray_process(script: &str) -> u32 {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("({script}) >/dev/null 2>&1 & echo $!"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    pub(crate) fn entry(pid: u32, socket: &Path) -> RegistryEntry {
        RegistryEntry {
            id: AgentId::new(),
            name: Some("bg-test".into()),
            group: None,
            pid,
            started_at: chrono::Utc::now(),
            provider: "mock".into(),
            model: "mock".into(),
            socket: socket.to_path_buf(),
            persona: None,
            ancestors: Vec::new(),
            turn: None,
        }
    }

    pub(crate) async fn gone(pid: u32) -> bool {
        for _ in 0..100 {
            if !pid_alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::ai::ToolCall;
    use serde_json::json;

    fn user(s: &str) -> Message {
        Message::User { content: s.into() }
    }

    fn system(s: &str) -> Message {
        Message::System { content: s.into() }
    }

    fn working_history() -> Vec<Message> {
        vec![
            system("PERSONA"),
            user("earlier question"),
            Message::Assistant {
                content: "earlier answer".into(),
                tool_calls: vec![],
                reasoning_content: None,
            },
            user("fix the build"),
            Message::Assistant {
                content: "looking".into(),
                tool_calls: vec![
                    ToolCall {
                        id: "c1".into(),
                        name: "bash".into(),
                        arguments: json!({"command": "make"}),
                    },
                    ToolCall {
                        id: "c2".into(),
                        name: "write".into(),
                        arguments: json!({"file_path": "a.txt"}),
                    },
                ],
                reasoning_content: None,
            },
            Message::ToolResult {
                tool_use_id: "c1".into(),
                content: "error: line 3".into(),
                is_error: true,
            },
        ]
    }

    fn prompt(history: &[Message], child_prompt: Option<&str>) -> String {
        continuation_prompt(&Continuation {
            parent: &"agent-PARENT".parse().unwrap(),
            history,
            child_prompt,
            not_run: &[("c2".into(), "write".into(), json!({"file_path": "a.txt"}))],
        })
    }

    #[test]
    fn the_prompt_holds_the_conversation_the_calls_and_the_state_of_the_work() {
        let text = prompt(&working_history(), Some("PERSONA"));
        for expected in [
            "earlier question",
            "earlier answer",
            // The call with its arguments, and its result.
            "<tool_call id=\"c1\" name=\"bash\">\n{\"command\":\"make\"}",
            "<tool_result id=\"c1\" status=\"failed\">\nerror: line 3",
            "<current_request>\nfix the build\n</current_request>",
            "- finished, failed: bash (id c1)",
            "- not run: write (id c2) {\"file_path\":\"a.txt\"}",
            "Do not repeat finished tool calls",
            "peer=\"agent-PARENT\", delivery=\"report\"",
        ] {
            assert!(text.contains(expected), "{expected:?} in:\n{text}");
        }
        assert!(!text.contains("finished: write"), "c2 has no result");
    }

    #[test]
    fn the_system_prompt_goes_along_only_when_the_sub_agent_has_another() {
        let mut history = working_history();
        history.insert(1, system("[Summary of 9 earlier message(s)]\nfacts"));
        let same = prompt(&history, Some("PERSONA"));
        assert!(!same.contains("PERSONA"));
        assert!(same.contains("facts"), "a summary is conversation");
        for other in [None, Some("ANOTHER")] {
            assert!(prompt(&history, other).contains("PERSONA"));
        }
    }

    #[test]
    fn work_without_a_finished_call_says_so() {
        let text = prompt(&[system("P"), user("hi")], Some("P"));
        assert!(text.contains("- no tool call has finished yet"));
    }

    #[tokio::test]
    async fn an_offer_is_for_its_own_turn_and_is_taken_once() {
        let dir = tempfile::tempdir().unwrap();
        let slot = HandOverSlot::default();
        let offer = |turn| {
            let (news, rx) = oneshot::channel();
            slot.offer(HandOverRequest {
                turn,
                // No socket: nothing is signalled when it is dropped.
                child: SpareAgent::new(entry(u32::MAX, &dir.path().join("none"))),
                child_prompt: None,
                news,
            });
            rx
        };
        let _rx = offer(2);
        assert!(slot.take(1).is_none(), "another turn's");
        assert!(slot.take(0).is_none(), "a peer's turn has no number");
        tokio::time::timeout(Duration::from_secs(1), slot.offered(2))
            .await
            .expect("offered before the wait");
        assert!(slot.take(2).is_some());
        assert!(slot.take(2).is_none());
        assert!(slot.withdraw().is_none(), "the agent has it");
        let _rx = offer(3);
        assert!(slot.withdraw().is_some());
        assert!(slot.take(3).is_none(), "withdrawn");
    }

    #[tokio::test]
    async fn a_waiting_agent_is_woken_by_the_offer() {
        let dir = tempfile::tempdir().unwrap();
        let slot = std::sync::Arc::new(HandOverSlot::default());
        let waiting = tokio::spawn({
            let slot = slot.clone();
            async move { slot.offered(1).await }
        });
        tokio::task::yield_now().await;
        let (news, _rx) = oneshot::channel();
        slot.offer(HandOverRequest {
            turn: 1,
            child: SpareAgent::new(entry(u32::MAX, &dir.path().join("none"))),
            child_prompt: None,
            news,
        });
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("woken")
            .unwrap();
    }

    #[tokio::test]
    async fn an_unused_sub_agent_ends_when_it_is_dropped_and_a_kept_one_stays() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s.sock");
        std::fs::write(&socket, "").unwrap();
        let dropped = stray_process("exec sleep 60");
        drop(SpareAgent::new(entry(dropped, &socket)));
        assert!(gone(dropped).await);

        let kept = stray_process("exec sleep 60");
        SpareAgent::new(entry(kept, &socket)).keep();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(pid_alive(kept));
        let mut spare = SpareAgent::new(entry(kept, &socket));
        assert!(spare.end().await);
        assert!(!pid_alive(kept));
    }

    #[tokio::test]
    async fn a_sub_agent_that_ignores_the_request_to_end_is_killed() {
        let deaf = stray_process("trap '' TERM; while :; do sleep 0.1; done");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut spare = SpareAgent::new(entry(deaf, std::path::Path::new("/nonexistent")));
        assert!(spare.end_within(Duration::from_millis(300)).await);
        assert!(!pid_alive(deaf));
    }
}
