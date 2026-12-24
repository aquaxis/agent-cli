//! The main agent of an interactive start: it gives every prompt to a
//! sub-agent and reports the answer. It makes no model call itself.
//!
//! One task owns all of it. The input loop and the IPC forwarder tell it what
//! was entered, each sub-agent's link tells it what happened, and what the user
//! has to see goes back as a [`Notice`]. A prompt leaves the task in exactly
//! one way, through [`Team::finish`] or [`Team::drop_waiting`], so none can end
//! unreported.

use std::collections::VecDeque;
use std::sync::Mutex;

use futures::future::BoxFuture;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;

use super::record::Record;
use super::*;
use crate::agent::ContextSource;
use crate::commands::SubAgent;
use crate::hand_over::{end_process, END_LIMIT};
use crate::ipc::link::{ToMain, ToSub};
use crate::ipc::TurnOutcome;
use crate::log::LogEvent;
use crate::permissions::{Decision, Ruleset};

/// How long a sub-agent may take to stop working on a cancelled prompt. A tool
/// that blocks it can keep it from noticing.
const CANCEL_LIMIT: Duration = Duration::from_secs(10);
/// How long it then has to end in an orderly way before it is killed. Short,
/// because the tool it does not let go of may still be changing things.
const UNRESPONSIVE_END_LIMIT: Duration = Duration::from_secs(2);
/// The same when the session ends.
const CLOSE_LIMIT: Duration = Duration::from_secs(1);
/// How long the last replies to other agents may take then.
const REPLY_LIMIT: Duration = Duration::from_secs(1);
/// Longer than [`Team::close`] can take: both limits, and the time a killed
/// process has to disappear.
pub(super) const CLOSE_AT_MOST: Duration = Duration::from_secs(6);

const LOST: &str = "the sub-agent ended without an answer; tools it ran may have taken effect";

/// Something to print above the prompt, styled already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Notice {
    /// To stdout: an answer.
    Out(String),
    /// To stderr: everything else.
    Err(String),
}

impl Notice {
    pub(super) fn print(&self, raw_mode: bool) {
        match self {
            Notice::Out(text) => raw_println(raw_mode, text),
            Notice::Err(text) => raw_eprintln(raw_mode, text),
        }
    }
}

/// What the Team needs of the world outside.
pub(super) trait Crew: Send + Sync + 'static {
    /// Start a sub-agent of this name. Dropping the future gives it up.
    fn start(&self, name: String) -> BoxFuture<'static, std::result::Result<SubAgent, String>>;
    /// See to it that the process is gone; `false` if that failed.
    fn end(&self, pid: u32, limit: Duration) -> BoxFuture<'static, bool>;
    /// Read the persona again. New sub-agents then start with it.
    fn reload_persona(&self) -> BoxFuture<'static, std::result::Result<String, String>>;
}

/// The real one: processes of this program.
pub(super) struct Processes {
    pub(super) state: Arc<ReplState>,
    /// What the command line said. The sub-agents apply it as this process did.
    pub(super) provider: Option<String>,
    pub(super) model: Option<String>,
}

impl Crew for Processes {
    fn start(&self, name: String) -> BoxFuture<'static, std::result::Result<SubAgent, String>> {
        let state = self.state.clone();
        let (provider, model) = (self.provider.clone(), self.model.clone());
        Box::pin(async move {
            let persona = state.persona.read().await.source_path.clone();
            let args = RunArgs {
                name: Some(name),
                group: state.group.as_ref().map(|g| g.to_string()),
                provider,
                model,
                persona: persona.map(|p| std::path::absolute(&p).unwrap_or(p)),
                ..RunArgs::default()
            };
            let mut chain = state.ancestors.clone();
            chain.push(state.id.clone());
            crate::commands::start_sub_agent(state.config_source.chain(), &args, &chain)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn end(&self, pid: u32, limit: Duration) -> BoxFuture<'static, bool> {
        Box::pin(end_process(pid, limit))
    }

    fn reload_persona(&self) -> BoxFuture<'static, std::result::Result<String, String>> {
        let state = self.state.clone();
        Box::pin(async move { apply_persona(&state).await })
    }
}

/// What the input loop sees of the Team.
pub(crate) struct TeamView {
    board: Mutex<Board>,
    /// Prompts handed in and prompts reported, counted apart: the loop counts
    /// one as it sends it and so knows of it before the Team does.
    sent: AtomicUsize,
    ended: AtomicUsize,
    /// The sub-agents are called `<prefix>-<n>`.
    prefix: String,
    /// The configured MCP servers, for `/tools`.
    pub(super) mcp_servers: Vec<String>,
}

#[derive(Default)]
struct Board {
    rows: Vec<BoardRow>,
    waiting: usize,
}

struct BoardRow {
    name: String,
    since: Instant,
    /// `None`: working, on what the registry says.
    phase: Option<&'static str>,
}

impl TeamView {
    pub(super) fn new(name: Option<&str>, id: &AgentId, mcp_servers: Vec<String>) -> Self {
        let prefix = match name {
            Some(name) => name.to_string(),
            // Several main agents can share a registry, and a lookup by name
            // takes the first match: a bare `sub-1` could be another session's.
            None => {
                let id = id.as_str().to_ascii_lowercase();
                format!("sub-{}", &id[id.len().saturating_sub(4)..])
            }
        };
        Self {
            board: Mutex::default(),
            sent: AtomicUsize::new(0),
            ended: AtomicUsize::new(0),
            prefix,
            mcp_servers,
        }
    }

    fn board(&self) -> std::sync::MutexGuard<'_, Board> {
        self.board.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn prompt_sent(&self) {
        self.sent.fetch_add(1, Ordering::SeqCst);
    }

    fn prompt_ended(&self) {
        self.ended.fetch_add(1, Ordering::SeqCst);
    }

    /// Prompts without a final report, waiting ones included.
    pub(super) fn open_prompts(&self) -> usize {
        let ended = self.ended.load(Ordering::SeqCst);
        self.sent.load(Ordering::SeqCst).saturating_sub(ended)
    }

    /// Whether an agent created by this one is a sub-agent of the Team. The
    /// name says it, also while the process is only starting or ending.
    pub(super) fn is_member(&self, name: Option<&str>) -> bool {
        name.and_then(|n| n.strip_prefix(self.prefix.as_str())?.strip_prefix('-'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }

    /// The status rows: one for each sub-agent with a prompt. `turn_of` looks
    /// up what the registry says a sub-agent is doing.
    pub(super) fn rows(
        &self,
        turn_of: impl Fn(&str) -> Option<String>,
        width: usize,
        glyph: char,
    ) -> Vec<String> {
        let board = self.board();
        let faces: Vec<_> = board
            .rows
            .iter()
            .map(|row| {
                let phase = match row.phase {
                    Some(phase) => phase.to_string(),
                    None => turn_of(&row.name).unwrap_or_else(|| "working".into()),
                };
                (row.name.clone(), row.since.elapsed(), Some(phase))
            })
            .collect();
        let waiting = match board.waiting {
            0 => String::new(),
            n => format!(" [{n} waiting]"),
        };
        let Some((last, others)) = faces.split_last() else {
            return Vec::new();
        };
        let mut rows = peer_status_rows(others, width, Some(glyph));
        // The number has to survive a narrow terminal, so the row is cut first.
        let last = peer_status_rows(
            std::slice::from_ref(last),
            width.saturating_sub(waiting.len()),
            Some(glyph),
        );
        rows.extend(last.into_iter().map(|row| row + &waiting));
        rows
    }
}

enum Origin {
    User,
    Peer {
        from: AgentId,
        reply_to: Option<PathBuf>,
    },
}

struct Job {
    id: u64,
    origin: Origin,
    text: String,
}

impl Job {
    fn is_users(&self) -> bool {
        matches!(self.origin, Origin::User)
    }
}

/// What waits, in the order it was entered.
enum Entry {
    Prompt(Job),
    Note(String),
    /// The two that wait for every prompt before them, and hold up what is
    /// behind them.
    Clear,
    Persona,
}

enum LinkState {
    Starting(AbortHandle),
    Up {
        id: AgentId,
        pid: u32,
        to_sub: mpsc::UnboundedSender<ToSub>,
    },
}

/// The prompt a sub-agent has.
struct Work {
    job: Job,
    /// The prompt as the sub-agent is to get it, until it has.
    message: Option<String>,
    since: Instant,
    /// The open question: its number, and the task that waits for the user.
    asking: Option<(u64, AbortHandle)>,
    /// Set once it is cancelled: when the patience ends.
    cancel_by: Option<Instant>,
}

struct Sub {
    key: u32,
    name: String,
    link: LinkState,
    work: Option<Work>,
    /// The part of the record it knows; see [`Record::last_seq`].
    seen: u64,
    /// Rises with every prompt that ends anywhere, so the highest was last.
    last_answer: u64,
}

/// News of the sub-agent with the key it comes with.
enum SubEvent {
    Started(std::result::Result<SubAgent, String>),
    Said(ToMain),
    /// The link is gone.
    Closed,
    /// The user's answer to question number `request`.
    Decided {
        request: u64,
        verdict: Verdict,
    },
}

/// What a Team is made with.
pub(super) struct TeamSetup {
    pub(super) crew: Arc<dyn Crew>,
    pub(super) view: Arc<TeamView>,
    pub(super) id: AgentId,
    /// `[spawn] max_children`.
    pub(super) max_children: u32,
    /// `[history] max_context_tokens`.
    pub(super) max_context_tokens: usize,
    pub(super) permissions: Arc<Ruleset>,
    pub(super) auto_approve: Arc<AtomicBool>,
    /// Whether a sub-agent can go on after a cancelled prompt. The backends
    /// with a session of their own may answer the next one with what was left
    /// of the cancelled.
    pub(super) reuse_after_cancel: bool,
    pub(super) show_tool_calls: bool,
    pub(super) theme: Theme,
    pub(super) log: Option<ConversationLog>,
    pub(super) notices: mpsc::UnboundedSender<Notice>,
    pub(super) approvals: mpsc::Sender<ApprovalRequest>,
}

pub(super) struct Team {
    setup: TeamSetup,
    limit: usize,
    subs: Vec<Sub>,
    waiting: VecDeque<Entry>,
    record: Record,
    next_job: u64,
    next_key: u32,
    answers: u64,
    events_tx: mpsc::UnboundedSender<(u32, SubEvent)>,
    events_rx: mpsc::UnboundedReceiver<(u32, SubEvent)>,
    /// Processes that were let go and are watched until they are gone.
    leaving: Vec<(String, u32)>,
    endings: JoinSet<(String, u32, bool)>,
    /// Each ends with what went wrong, if anything.
    replies: JoinSet<Option<String>>,
}

impl Team {
    pub(super) fn new(setup: TeamSetup) -> Self {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        Self {
            // 0 forbids agents that a model starts on its own. A session that
            // can never answer is not what it means.
            limit: setup.max_children.max(1) as usize,
            record: Record::new(setup.max_context_tokens),
            setup,
            subs: Vec::new(),
            waiting: VecDeque::new(),
            next_job: 0,
            next_key: 0,
            answers: 0,
            events_tx,
            events_rx,
            leaving: Vec::new(),
            endings: JoinSet::new(),
            replies: JoinSet::new(),
        }
    }

    /// Work until nobody can enter anything any more, then end every
    /// sub-agent.
    pub(super) async fn run(mut self, mut input_rx: mpsc::Receiver<AgentInput>) {
        loop {
            let deadline = self
                .subs
                .iter()
                .filter_map(|s| s.work.as_ref()?.cancel_by)
                .min();
            tokio::select! {
                input = input_rx.recv() => match input {
                    Some(input) => self.take_input(input).await,
                    None => break,
                },
                Some((key, event)) = self.events_rx.recv() => self.take_event(key, event).await,
                Some(ended) = self.endings.join_next() => self.process_ended(ended.ok()),
                Some(sent) = self.replies.join_next() => self.reply_sent(sent.ok().flatten()),
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)),
                    if deadline.is_some() => self.end_unresponsive().await,
            }
            self.pump().await;
            self.publish();
        }
        self.close().await;
    }

    // --- what comes in ---------------------------------------------------

    async fn take_input(&mut self, input: AgentInput) {
        match input {
            AgentInput::UserPrompt(text) => {
                self.log(LogEvent::User { text: &text }).await;
                let id = self.new_job_id();
                let line = text.clone();
                let origin = Origin::User;
                self.waiting
                    .push_back(Entry::Prompt(Job { id, origin, text }));
                self.pump().await;
                if self.is_waiting(id) {
                    self.info_line(&queued_notice(&line, PromptRenderer::terminal_width()));
                }
            }
            AgentInput::PeerPrompt {
                from,
                from_name,
                text,
                reply_to,
            } => {
                let peer = from.as_str();
                self.log(LogEvent::PeerPrompt {
                    from: peer,
                    text: &text,
                })
                .await;
                if self.is_own(&from) {
                    self.refuse_own(&from, reply_to);
                    return;
                }
                let header = match &from_name {
                    Some(n) => format!("[peer prompt from {n} ({from})]"),
                    None => format!("[peer prompt from {from}]"),
                };
                let id = self.new_job_id();
                self.info(&format!("peer prompt received from {from}"));
                self.waiting.push_back(Entry::Prompt(Job {
                    id,
                    origin: Origin::Peer { from, reply_to },
                    text: format!("{header}\n{text}"),
                }));
                self.pump().await;
                if self.is_waiting(id) {
                    let line = format!("{header} {text}");
                    self.info_line(&queued_notice(&line, PromptRenderer::terminal_width()));
                }
            }
            AgentInput::Context { text, source } => {
                match &source {
                    ContextSource::Shell { command, status } => {
                        self.log(LogEvent::Shell {
                            command,
                            status,
                            output: &text,
                        })
                        .await;
                    }
                    ContextSource::Peer { from, from_name } => {
                        self.log(LogEvent::PeerContext {
                            from: from.as_str(),
                            text: &text,
                        })
                        .await;
                        let who = match from_name {
                            Some(n) => format!("{n} ({from})"),
                            None => from.to_string(),
                        };
                        let count = text.chars().count();
                        self.info(&format!(
                            "peer report from {who}: {count} characters added to the conversation"
                        ));
                    }
                }
                self.waiting.push_back(Entry::Note(text));
            }
            AgentInput::ClearHistory => self.enter_barrier(Entry::Clear, "/clear").await,
            AgentInput::SetSystemPrompt(_) => {
                self.enter_barrier(Entry::Persona, "/reload-persona").await;
            }
            AgentInput::Cancel => self.cancel_latest().await,
            // A sub-agent's own; nobody sends it here.
            AgentInput::Assigned { .. } => {}
        }
    }

    async fn enter_barrier(&mut self, entry: Entry, line: &str) {
        self.waiting.push_back(entry);
        self.pump().await;
        if !self.waiting.is_empty() {
            self.info_line(&format!("[queued] {line}"));
        }
    }

    async fn take_event(&mut self, key: u32, event: SubEvent) {
        let Some(at) = self.subs.iter().position(|s| s.key == key) else {
            // It was let go meanwhile. Its link is dropped here if it was only
            // just ready, and that ends it.
            if let SubEvent::Started(Ok(sub)) = event {
                self.watch_end(format!("sub-agent {}", sub.id), sub.pid, END_LIMIT);
            }
            return;
        };
        match event {
            SubEvent::Started(Ok(sub)) => {
                let SubAgent {
                    id,
                    pid,
                    model,
                    to_sub,
                    mut from_sub,
                } = sub;
                tracing::debug!(%id, pid, model, "sub-agent ready");
                self.subs[at].link = LinkState::Up { id, pid, to_sub };
                let events = self.events_tx.clone();
                tokio::spawn(async move {
                    while let Some(message) = from_sub.recv().await {
                        let _ = events.send((key, SubEvent::Said(message)));
                    }
                    let _ = events.send((key, SubEvent::Closed));
                });
                self.send_prompt(at);
            }
            SubEvent::Started(Err(why)) => {
                let message = format!("the sub-agent did not start: {why}");
                self.finish(at, TurnOutcome::Failed { message }, "").await;
                self.dismiss(at, END_LIMIT);
            }
            SubEvent::Said(ToMain::Ask {
                request,
                job,
                tool,
                args,
            }) => self.asked(at, request, job, tool, args),
            SubEvent::Said(ToMain::Done { job, outcome, text }) => {
                if self.current_job(at) != Some(job) {
                    tracing::debug!(job, "a sub-agent reported a prompt it does not have");
                    return;
                }
                let cancelled = outcome == TurnOutcome::Cancelled;
                self.finish(at, outcome, &text).await;
                if cancelled && !self.setup.reuse_after_cancel {
                    self.dismiss(at, END_LIMIT);
                }
            }
            SubEvent::Said(other) => {
                tracing::debug!(?other, "unexpected message from a sub-agent");
            }
            SubEvent::Closed => {
                match &self.subs[at].work {
                    Some(work) => {
                        let outcome = if work.cancel_by.is_some() {
                            TurnOutcome::Cancelled
                        } else {
                            TurnOutcome::Failed {
                                message: LOST.to_string(),
                            }
                        };
                        self.finish(at, outcome, "").await;
                    }
                    None => {
                        let name = self.subs[at].name.clone();
                        self.info(&format!(
                            "{name} has ended; the next sub-agent gets the conversation"
                        ));
                    }
                }
                self.dismiss(at, END_LIMIT);
            }
            SubEvent::Decided { request, verdict } => {
                let Sub { link, work, .. } = &mut self.subs[at];
                let Some(work) = work else { return };
                if work.asking.take_if(|(open, _)| *open == request).is_none() {
                    return;
                }
                if verdict == Verdict::Cancel {
                    self.cancel(at).await;
                } else if let LinkState::Up { to_sub, .. } = link {
                    let approved = verdict == Verdict::Yes;
                    let _ = to_sub.send(ToSub::Answer { request, approved });
                }
            }
        }
    }

    /// A tool call: this process's rules, `/auto` or the user decide.
    fn asked(&mut self, at: usize, request: u64, job: u64, tool: String, args: serde_json::Value) {
        let stale = self.current_job(at) != Some(job);
        let sub = &mut self.subs[at];
        let LinkState::Up { to_sub, .. } = &sub.link else {
            return;
        };
        let answer = |approved| drop(to_sub.send(ToSub::Answer { request, approved }));
        let work = match &mut sub.work {
            Some(work) if !stale && work.cancel_by.is_none() => work,
            _ => return answer(false),
        };
        let line = match self.setup.permissions.decide(&tool, &args) {
            Decision::Deny(rule) => {
                answer(false);
                Some(format!(
                    "[info] {}: {tool} denied by permission rule: {}",
                    sub.name, rule.raw
                ))
            }
            decision => {
                let allowed = matches!(decision, Decision::Allow(_));
                if allowed || self.setup.auto_approve.load(Ordering::SeqCst) {
                    answer(true);
                    self.setup
                        .show_tool_calls
                        .then(|| approved_call_line(&sub.name, &tool, &args))
                } else {
                    let (response, verdict) = oneshot::channel();
                    let question = ApprovalRequest {
                        asker: Some(sub.name.clone()),
                        tool_name: tool,
                        args,
                        response,
                    };
                    let (approvals, events) =
                        (self.setup.approvals.clone(), self.events_tx.clone());
                    let key = sub.key;
                    // Aborting it drops `verdict`, which closes the question
                    // wherever it is by then.
                    let task = tokio::spawn(async move {
                        let verdict = match approvals.send(question).await {
                            Ok(()) => verdict.await.unwrap_or(Verdict::No),
                            Err(_) => Verdict::No,
                        };
                        let _ = events.send((key, SubEvent::Decided { request, verdict }));
                    });
                    work.asking = Some((request, task.abort_handle()));
                    None
                }
            }
        };
        if let Some(line) = line {
            self.info_line(&one_row(&visible(&line)));
        }
    }

    // --- assignment ------------------------------------------------------

    /// Carry out what can be carried out, in the order it was entered.
    async fn pump(&mut self) {
        while let Some(next) = self.waiting.pop_front() {
            match next {
                Entry::Prompt(job) => match self.free_sub() {
                    Some(at) => self.assign(at, job),
                    None => return self.waiting.push_front(Entry::Prompt(job)),
                },
                Entry::Note(text) => self.record.note(&text),
                barrier if self.subs.iter().any(|s| s.work.is_some()) => {
                    return self.waiting.push_front(barrier);
                }
                Entry::Clear => {
                    self.dismiss_all(END_LIMIT);
                    let count = self.record.clear();
                    self.info(&format!(
                        "conversation cleared ({count} entries removed; persona retained)"
                    ));
                }
                Entry::Persona => match self.setup.crew.reload_persona().await {
                    Ok(message) => {
                        self.dismiss_all(END_LIMIT);
                        self.info(&message);
                    }
                    Err(why) => self.failure(&format!("[error] {why}")),
                },
            }
        }
    }

    /// The idle sub-agent that answered last, or a new one while the limit
    /// allows it.
    fn free_sub(&mut self) -> Option<usize> {
        let idle = (0..self.subs.len())
            .filter(|&at| self.subs[at].work.is_none())
            .max_by_key(|&at| self.subs[at].last_answer);
        if idle.is_some() || self.subs.len() >= self.limit {
            return idle;
        }
        self.next_key += 1;
        let key = self.next_key;
        let name = format!("{}-{key}", self.setup.view.prefix);
        let (starting, events) = (self.setup.crew.start(name.clone()), self.events_tx.clone());
        let task = tokio::spawn(async move {
            let _ = events.send((key, SubEvent::Started(starting.await)));
        });
        self.subs.push(Sub {
            key,
            name,
            link: LinkState::Starting(task.abort_handle()),
            work: None,
            seen: 0,
            last_answer: 0,
        });
        Some(self.subs.len() - 1)
    }

    fn assign(&mut self, at: usize, job: Job) {
        let sub = &mut self.subs[at];
        // Put together here and not when it is sent, so that what is entered
        // while the sub-agent starts is not in it.
        let message = self.record.message(sub.key, sub.seen, &job.text);
        self.record.prompt(job.id, sub.key, &job.text);
        sub.seen = self.record.last_seq();
        sub.work = Some(Work {
            job,
            message: Some(message),
            since: Instant::now(),
            asking: None,
            cancel_by: None,
        });
        // One that is starting gets it when it is ready.
        self.send_prompt(at);
    }

    /// Called when a sub-agent that is up gets a prompt, and when one that has a
    /// prompt comes up.
    fn send_prompt(&mut self, at: usize) {
        let sub = &mut self.subs[at];
        let (LinkState::Up { to_sub, .. }, Some(work)) = (&sub.link, &mut sub.work) else {
            return;
        };
        if let Some(text) = work.message.take() {
            // If the link is lost already, its end follows and is reported.
            let job = work.job.id;
            let _ = to_sub.send(ToSub::Run { job, text });
        }
    }

    // --- cancellation ----------------------------------------------------

    /// `Esc`, `Ctrl-C` or `/cancel`: drop what waits and cancel the latest
    /// running prompt. The user's own come first; another agent's is taken only
    /// when none of those is left.
    async fn cancel_latest(&mut self) {
        let dropped = self.drop_waiting().await;
        let latest = |users: bool, cancelled: bool| {
            (0..self.subs.len())
                .filter_map(|at| Some((at, self.subs[at].work.as_ref()?)))
                .filter(|(_, work)| {
                    work.job.is_users() == users && work.cancel_by.is_some() == cancelled
                })
                .max_by_key(|(_, work)| work.job.id)
                .map(|(at, _)| at)
        };
        if let Some(at) = latest(true, false) {
            return self.cancel(at).await;
        }
        if dropped {
            return;
        }
        let stopping = latest(true, true).or_else(|| match latest(false, false) {
            Some(_) => None,
            None => latest(false, true),
        });
        if let Some(at) = stopping {
            let name = &self.subs[at].name;
            let limit = CANCEL_LIMIT.as_secs();
            self.info(&format!(
                "{name} is still stopping; it is ended {limit} s after the cancellation"
            ));
        } else if let Some(at) = latest(false, false) {
            self.cancel(at).await;
        } else {
            self.info("nothing to cancel");
        }
    }

    /// Drop the lines the user has waiting; `false` if there are none. What
    /// other agents asked, and what is only a note, stays.
    async fn drop_waiting(&mut self) -> bool {
        let mut dropped = 0;
        for entry in std::mem::take(&mut self.waiting) {
            match entry {
                Entry::Prompt(job) if job.is_users() => {
                    dropped += 1;
                    self.setup.view.prompt_ended();
                }
                Entry::Clear | Entry::Persona => dropped += 1,
                kept => self.waiting.push_back(kept),
            }
        }
        if dropped > 0 {
            let message = dropped_notice(dropped);
            self.log(LogEvent::System { message: &message }).await;
            self.info_line(&message);
        }
        dropped > 0
    }

    async fn cancel(&mut self, at: usize) {
        let Sub {
            name, link, work, ..
        } = &mut self.subs[at];
        let Some(work) = work else { return };
        let name = name.clone();
        if let Some((_, question)) = work.asking.take() {
            question.abort();
        }
        match link {
            // It has not been given the prompt, and now never will be.
            LinkState::Starting(_) => {
                self.finish(at, TurnOutcome::Cancelled, "").await;
                self.dismiss(at, END_LIMIT);
            }
            LinkState::Up { to_sub, .. } => {
                let _ = to_sub.send(ToSub::Cancel { job: work.job.id });
                work.cancel_by = Some(Instant::now() + CANCEL_LIMIT);
                self.info(&format!("cancelling {name}"));
            }
        }
    }

    /// End the sub-agents that did not stop in time.
    async fn end_unresponsive(&mut self) {
        let now = Instant::now();
        while let Some(at) = self.subs.iter().position(|s| {
            s.work
                .as_ref()
                .and_then(|w| w.cancel_by)
                .is_some_and(|by| by <= now)
        }) {
            let name = self.subs[at].name.clone();
            self.finish(at, TurnOutcome::Cancelled, "").await;
            self.failure(&format!(
                "[info] {name} did not stop within {} s; ending its process. What it was doing \
                 may have taken effect",
                CANCEL_LIMIT.as_secs()
            ));
            self.dismiss(at, UNRESPONSIVE_END_LIMIT);
        }
    }

    // --- the end of a prompt, of a sub-agent and of the session -----------

    /// The prompt of `subs[at]` has ended: report it to whoever entered it.
    async fn finish(&mut self, at: usize, outcome: TurnOutcome, text: &str) {
        let sub = &mut self.subs[at];
        let Some(work) = sub.work.take() else { return };
        self.answers += 1;
        sub.last_answer = self.answers;
        if let Some((_, question)) = work.asking {
            question.abort();
        }
        let (key, name) = (sub.key, sub.name.clone());
        let Work { job, since, .. } = work;
        self.record.answer(job.id, key, &name, &outcome, text);

        let took = format_elapsed(since.elapsed());
        let text = printable(text);
        let text = text.trim_end();
        let partial = if text.is_empty() {
            String::new()
        } else {
            format!("\npartial answer:\n{text}")
        };
        let theme = self.setup.theme;
        let notice = match &outcome {
            TurnOutcome::Answered => {
                let head = one_row(&format!("[answer] {name} · {took} · {}", job.text));
                let body = if text.is_empty() { "(no text)" } else { text };
                Notice::Out(format!("{}\n{body}", theme.out(Role::AnswerMarker, &head)))
            }
            TurnOutcome::Failed { message } => {
                let head = one_row(&format!("[failed] {name} · {took} · {}", job.text));
                let what = format!("{head}\n{}", printable(message).trim_end());
                Notice::Err(style_rows(&theme, Role::Failure, &what) + &partial)
            }
            TurnOutcome::Cancelled => {
                let head = one_row(&format!("[info] {name}: cancelled by user · {}", job.text));
                Notice::Err(style_rows(&theme, Role::Info, &head) + &partial)
            }
        };
        self.say(notice);

        if !text.is_empty() {
            self.log(LogEvent::Assistant { text }).await;
        }
        let ended_by = match &outcome {
            TurnOutcome::Answered => None,
            TurnOutcome::Failed { message } => Some(format!("{name}: {message}")),
            TurnOutcome::Cancelled => Some(format!("{name}: cancelled by user")),
        };
        if let Some(message) = &ended_by {
            self.log(LogEvent::Error { message }).await;
        }
        self.reply(job.origin, outcome, text);
        self.setup.view.prompt_ended();
    }

    /// Tell another agent that waits what became of its prompt.
    fn reply(&mut self, origin: Origin, outcome: TurnOutcome, text: &str) {
        let Origin::Peer {
            reply_to: Some(socket),
            from,
        } = origin
        else {
            return;
        };
        let reply = IpcMessage::PromptReply {
            from: self.setup.id.clone(),
            text: outcome.reply_text(text),
            outcome: Some(outcome),
        };
        // Not awaited: a peer that does not listen must not hold up the others.
        self.replies.spawn(async move {
            let sent = crate::ipc::client::send(&socket, &reply).await;
            sent.err()
                .map(|e| format!("[error] the reply to {from} was not sent: {e}"))
        });
    }

    fn reply_sent(&self, failure: Option<String>) {
        if let Some(line) = failure {
            self.failure(&line);
        }
    }

    /// A sub-agent asks the main agent for work. It would make this one start
    /// agents at a sub-agent's wish, or wait for the very slot the asker has.
    fn refuse_own(&mut self, from: &AgentId, reply_to: Option<PathBuf>) {
        let message =
            "the main agent only assigns prompts; give the result in your answer".to_string();
        self.info(&format!("a prompt from the sub-agent {from} was refused"));
        let from = from.clone();
        self.reply(
            Origin::Peer { from, reply_to },
            TurnOutcome::Failed { message },
            "",
        );
        self.setup.view.prompt_ended();
    }

    /// Let a sub-agent without a prompt go. It ends when its link is dropped;
    /// after `limit` it is killed.
    fn dismiss(&mut self, at: usize, limit: Duration) {
        let sub = self.subs.remove(at);
        match sub.link {
            LinkState::Starting(task) => task.abort(),
            LinkState::Up { pid, .. } => self.watch_end(sub.name, pid, limit),
        }
    }

    fn dismiss_all(&mut self, limit: Duration) {
        while !self.subs.is_empty() {
            self.dismiss(0, limit);
        }
    }

    fn watch_end(&mut self, name: String, pid: u32, limit: Duration) {
        self.leaving.push((name.clone(), pid));
        let ending = self.setup.crew.end(pid, limit);
        self.endings.spawn(async move { (name, pid, ending.await) });
    }

    fn process_ended(&mut self, ended: Option<(String, u32, bool)>) {
        let Some((name, pid, gone)) = ended else {
            return;
        };
        self.leaving.retain(|(_, leaving)| *leaving != pid);
        if !gone {
            self.failure(&format!("[error] {name} could not be ended (pid {pid})"));
        }
    }

    async fn close(&mut self) {
        // What has arrived is still reported.
        while let Ok((key, event)) = self.events_rx.try_recv() {
            self.take_event(key, event).await;
        }
        let running: Vec<Job> = self
            .subs
            .iter_mut()
            .filter_map(|sub| {
                let work = sub.work.take()?;
                if let Some((_, question)) = work.asking {
                    question.abort();
                }
                Some(work.job)
            })
            .collect();
        let stopped = running.len();
        let waiting = std::mem::take(&mut self.waiting);
        let waiting: Vec<Job> = waiting
            .into_iter()
            .filter_map(|entry| match entry {
                Entry::Prompt(job) => Some(job),
                _ => None,
            })
            .collect();
        let dropped = waiting.len();
        for job in running.into_iter().chain(waiting) {
            self.reply(job.origin, TurnOutcome::Cancelled, "");
            self.setup.view.prompt_ended();
        }
        if stopped + dropped > 0 {
            let prompts = if stopped == 1 { "prompt" } else { "prompts" };
            let mut message = format!("{stopped} {prompts} in progress stopped");
            if dropped > 0 {
                message.push_str(&format!(", {dropped} waiting dropped"));
            }
            self.log(LogEvent::System { message: &message }).await;
            self.info(&message);
        }
        self.publish();

        // The ones let go before get no more time than the others.
        self.endings.abort_all();
        while self.endings.join_next().await.is_some() {}
        for (name, pid) in std::mem::take(&mut self.leaving) {
            self.watch_end(name, pid, CLOSE_LIMIT);
        }
        self.dismiss_all(CLOSE_LIMIT);
        while let Some(ended) = self.endings.join_next().await {
            self.process_ended(ended.ok());
        }
        let _ = tokio::time::timeout(REPLY_LIMIT, async {
            while let Some(sent) = self.replies.join_next().await {
                self.reply_sent(sent.ok().flatten());
            }
        })
        .await;
    }

    // --- helpers ---------------------------------------------------------

    fn new_job_id(&mut self) -> u64 {
        self.next_job += 1;
        self.next_job
    }

    fn is_waiting(&self, id: u64) -> bool {
        self.waiting
            .iter()
            .any(|e| matches!(e, Entry::Prompt(job) if job.id == id))
    }

    fn is_own(&self, from: &AgentId) -> bool {
        self.subs
            .iter()
            .any(|s| matches!(&s.link, LinkState::Up { id, .. } if id == from))
    }

    fn current_job(&self, at: usize) -> Option<u64> {
        self.subs[at].work.as_ref().map(|work| work.job.id)
    }

    fn publish(&self) {
        let rows = self.subs.iter().filter_map(|sub| {
            let work = sub.work.as_ref()?;
            let phase = match &sub.link {
                LinkState::Starting(_) => Some("starting"),
                _ if work.cancel_by.is_some() => Some("cancelling"),
                _ if work.asking.is_some() => Some("waiting for approval"),
                _ => None,
            };
            Some(BoardRow {
                name: sub.name.clone(),
                since: work.since,
                phase,
            })
        });
        let board = Board {
            rows: rows.collect(),
            waiting: self
                .waiting
                .iter()
                .filter(|e| matches!(e, Entry::Prompt(_)))
                .count(),
        };
        *self.setup.view.board() = board;
    }

    async fn log(&self, event: LogEvent<'_>) {
        if let Some(log) = &self.setup.log {
            log.write(event).await.ok();
        }
    }

    fn info(&self, message: &str) {
        self.info_line(&format!("[info] {message}"));
    }

    fn info_line(&self, line: &str) {
        self.say(Notice::Err(style_rows(
            &self.setup.theme,
            Role::Info,
            &printable(line),
        )));
    }

    fn failure(&self, line: &str) {
        self.say(Notice::Err(style_rows(
            &self.setup.theme,
            Role::Failure,
            &printable(line),
        )));
    }

    fn say(&self, notice: Notice) {
        // The loop is gone when the session ends; the screen is ordinary then.
        if let Err(unsent) = self.setup.notices.send(notice) {
            unsent.0.print(false);
        }
    }
}

/// `text` without what acts on the display: it comes from a model.
fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
        .collect()
}

/// `text` on one row of the screen.
fn one_row(text: &str) -> String {
    crate::editor::truncate_display(
        &printable(&crate::editor::flatten_one_line(text)),
        PromptRenderer::terminal_width().saturating_sub(1),
    )
}

/// The line for a call that ran without a question.
pub(super) fn approved_call_line(sub: &str, tool: &str, args: &serde_json::Value) -> String {
    one_row(&visible(&format!("[tool-call] {sub} {tool} {args}")))
}

#[cfg(test)]
mod tests {
    //! The Team against sub-agents made of channels. Time is paused, so a
    //! limit passes as soon as nobody has anything left to do.
    use super::*;

    /// The test's end of one sub-agent.
    struct Fake {
        name: String,
        id: AgentId,
        /// Say how the start went.
        ready: oneshot::Sender<std::result::Result<SubAgent, String>>,
    }

    struct Live {
        name: String,
        id: AgentId,
        from_main: mpsc::UnboundedReceiver<ToSub>,
        to_main: mpsc::UnboundedSender<ToMain>,
    }

    impl Fake {
        fn ready(self, pid: u32) -> Live {
            let (to_sub, from_main) = mpsc::unbounded_channel();
            let (to_main, from_sub) = mpsc::unbounded_channel();
            let id = self.id.clone();
            let _ = self.ready.send(Ok(SubAgent {
                id,
                pid,
                model: "m".into(),
                to_sub,
                from_sub,
            }));
            Live {
                name: self.name,
                id: self.id,
                from_main,
                to_main,
            }
        }
    }

    impl Live {
        async fn run(&mut self) -> (u64, String) {
            match self.from_main.recv().await {
                Some(ToSub::Run { job, text }) => (job, text),
                other => panic!("{}: {other:?}", self.name),
            }
        }

        fn done(&self, job: u64, outcome: TurnOutcome, text: &str) {
            let text = text.to_string();
            let _ = self.to_main.send(ToMain::Done { job, outcome, text });
        }

        /// Take one prompt and answer it.
        async fn answer(&mut self, text: &str) -> String {
            let (job, prompt) = self.run().await;
            self.done(job, TurnOutcome::Answered, text);
            prompt
        }

        fn ask(&self, request: u64, job: u64, command: &str) {
            let _ = self.to_main.send(ToMain::Ask {
                request,
                job,
                tool: "bash".into(),
                args: serde_json::json!({ "command": command }),
            });
        }
    }

    struct FakeCrew {
        born: mpsc::UnboundedSender<Fake>,
        ended: Arc<Mutex<Vec<u32>>>,
        persona: std::result::Result<String, String>,
    }

    impl Crew for FakeCrew {
        fn start(&self, name: String) -> BoxFuture<'static, std::result::Result<SubAgent, String>> {
            let (ready, started) = oneshot::channel();
            let id = AgentId::new();
            let _ = self.born.send(Fake { name, id, ready });
            Box::pin(async move { started.await.unwrap_or_else(|_| Err("dropped".into())) })
        }

        fn end(&self, pid: u32, _limit: Duration) -> BoxFuture<'static, bool> {
            self.ended.lock().unwrap().push(pid);
            // Number 13 cannot be killed.
            Box::pin(async move { pid != 13 })
        }

        fn reload_persona(&self) -> BoxFuture<'static, std::result::Result<String, String>> {
            let result = self.persona.clone();
            Box::pin(async move { result })
        }
    }

    struct Rig {
        input: Option<mpsc::Sender<AgentInput>>,
        notices: mpsc::UnboundedReceiver<Notice>,
        approvals: mpsc::Receiver<ApprovalRequest>,
        born: mpsc::UnboundedReceiver<Fake>,
        ended: Arc<Mutex<Vec<u32>>>,
        view: Arc<TeamView>,
        auto: Arc<AtomicBool>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Rig {
        fn new(max_children: u32) -> Self {
            Self::with(max_children, |_| {})
        }

        fn with(max_children: u32, change: impl FnOnce(&mut TeamSetup)) -> Self {
            Self::build(max_children, Ok("persona reloaded".into()), change)
        }

        fn build(
            max_children: u32,
            persona: std::result::Result<String, String>,
            change: impl FnOnce(&mut TeamSetup),
        ) -> Self {
            let (born_tx, born) = mpsc::unbounded_channel();
            let (notices_tx, notices) = mpsc::unbounded_channel();
            let (approvals_tx, approvals) = mpsc::channel(8);
            let (input, input_rx) = mpsc::channel(32);
            let ended = Arc::<Mutex<Vec<u32>>>::default();
            let id = AgentId::new();
            let view = Arc::new(TeamView::new(Some("main"), &id, Vec::new()));
            let auto = Arc::<AtomicBool>::default();
            let mut setup = TeamSetup {
                crew: Arc::new(FakeCrew {
                    born: born_tx,
                    ended: ended.clone(),
                    persona,
                }),
                view: view.clone(),
                id,
                max_children,
                max_context_tokens: 24_000,
                permissions: Arc::default(),
                auto_approve: auto.clone(),
                reuse_after_cancel: true,
                show_tool_calls: true,
                theme: Theme::plain(),
                log: None,
                notices: notices_tx,
                approvals: approvals_tx,
            };
            change(&mut setup);
            Rig {
                input: Some(input),
                notices,
                approvals,
                born,
                ended,
                view,
                auto,
                task: tokio::spawn(Team::new(setup).run(input_rx)),
            }
        }

        async fn send(&self, input: AgentInput) {
            if matches!(
                input,
                AgentInput::UserPrompt(_) | AgentInput::PeerPrompt { .. }
            ) {
                self.view.prompt_sent();
            }
            self.input.as_ref().unwrap().send(input).await.unwrap();
        }

        async fn prompt(&self, text: &str) {
            self.send(AgentInput::UserPrompt(text.into())).await;
        }

        async fn peer(&self, from: &AgentId, text: &str) {
            self.send(AgentInput::PeerPrompt {
                from: from.clone(),
                from_name: None,
                text: text.into(),
                reply_to: None,
            })
            .await;
        }

        async fn sub(&mut self, pid: u32) -> Live {
            self.born.recv().await.expect("a new sub-agent").ready(pid)
        }

        /// Wait until everybody has done what there is to do.
        async fn settle(&self) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        async fn shown(&mut self) -> Vec<String> {
            self.settle().await;
            let mut out = Vec::new();
            while let Ok(notice) = self.notices.try_recv() {
                out.push(match notice {
                    Notice::Out(text) | Notice::Err(text) => text,
                });
            }
            out
        }

        /// No sub-agent has been started that the test does not know of.
        fn none_born(&mut self) -> bool {
            self.born.try_recv().is_err()
        }

        fn ended(&self) -> Vec<u32> {
            self.ended.lock().unwrap().clone()
        }

        fn rows(&self) -> Vec<String> {
            self.view.rows(|_| None, 79, '*')
        }
    }

    fn nothing(live: &mut Live) -> bool {
        live.from_main.try_recv().is_err()
    }

    #[tokio::test(start_paused = true)]
    async fn a_prompt_is_answered_and_its_sub_agent_reused() {
        let mut rig = Rig::new(4);
        rig.prompt("one\nmore").await;
        let mut a = rig.sub(1).await;
        assert_eq!(a.name, "main-1");
        assert_eq!(rig.view.open_prompts(), 1);
        assert_eq!(a.answer("first\u{1b}[2J").await, "one\nmore");
        let shown = rig.shown().await;
        assert_eq!(shown.len(), 1);
        assert!(shown[0].starts_with("[answer] main-1 · 0.0s · one"));
        assert!(shown[0].ends_with("\nfirst[2J"), "no escape: {shown:?}");
        assert_eq!(rig.view.open_prompts(), 0);
        assert!(rig.rows().is_empty(), "an idle one has no row");

        rig.prompt("two").await;
        assert_eq!(a.answer("").await, "two", "it knows the rest itself");
        assert!(rig.shown().await[0].ends_with("(no text)"));
        assert!(rig.none_born());
    }

    #[tokio::test(start_paused = true)]
    async fn prompts_run_side_by_side_up_to_the_limit_and_then_wait() {
        let mut rig = Rig::new(2);
        for text in ["one", "two", "three", "four"] {
            rig.prompt(text).await;
        }
        let (mut a, mut b) = (rig.sub(1).await, rig.sub(2).await);
        assert_eq!(rig.shown().await, ["[queued] three", "[queued] four"]);
        assert!(rig.none_born());
        let rows = rig.rows();
        assert_eq!(rows.len(), 2);
        assert!(rows[1].ends_with(" [2 waiting]"), "{rows:?}");

        assert_eq!(a.run().await.1, "one");
        let (job, text) = b.run().await;
        assert!(text.contains("<prompt n=\"1\" state=\"in progress"));
        assert!(text.ends_with("\n\ntwo"));
        b.done(job, TurnOutcome::Answered, "2");
        // The free one takes the next, without what it did itself.
        let (_, text) = b.run().await;
        assert_eq!(text, "three", "all else was in its first message");
        assert!(nothing(&mut a));
    }

    #[tokio::test(start_paused = true)]
    async fn the_one_that_answered_last_goes_on() {
        let mut rig = Rig::new(4);
        rig.prompt("one").await;
        rig.prompt("two").await;
        let (mut a, mut b) = (rig.sub(1).await, rig.sub(2).await);
        b.answer("2").await;
        rig.settle().await;
        a.answer("1").await;
        rig.settle().await;
        rig.prompt("three").await;
        let (_, text) = a.run().await;
        assert!(text.contains("<answer n=\"2\" by=\"main-2\" result=\"answered\">2<"));
        assert!(!text.contains("n=\"1\""), "{text}");
        assert!(nothing(&mut b) && rig.none_born());
    }

    #[tokio::test(start_paused = true)]
    async fn a_limit_of_nothing_means_one() {
        let mut rig = Rig::new(0);
        rig.prompt("one").await;
        rig.prompt("two").await;
        let mut a = rig.sub(1).await;
        a.answer("1").await;
        assert_eq!(a.run().await.1, "two");
        assert!(rig.none_born());
    }

    #[tokio::test(start_paused = true)]
    async fn clear_keeps_its_place_in_the_order() {
        let mut rig = Rig::new(4);
        rig.prompt("one").await;
        rig.send(AgentInput::ClearHistory).await;
        rig.prompt("two").await;
        let mut a = rig.sub(1).await;
        assert_eq!(rig.shown().await, ["[queued] /clear", "[queued] two"]);
        assert!(rig.none_born(), "nothing overtakes it");
        a.answer("1").await;
        let mut b = rig.sub(2).await;
        assert_eq!(b.run().await.1, "two", "nothing is left of before");
        assert!(a.from_main.recv().await.is_none(), "the old one is let go");
        assert_eq!(rig.ended(), [1]);
        assert!(rig.shown().await[1].contains("conversation cleared (2 entries"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_persona_gets_new_sub_agents_that_know_the_conversation() {
        let mut rig = Rig::new(4);
        rig.prompt("one").await;
        let mut a = rig.sub(1).await;
        a.answer("1").await;
        rig.settle().await;
        rig.send(AgentInput::SetSystemPrompt("s".into())).await;
        rig.prompt("two").await;
        let mut b = rig.sub(2).await;
        assert!(b.run().await.1.contains(">1</answer>"));
        assert_eq!(rig.ended(), [1]);
        assert_eq!(rig.shown().await[1], "[info] persona reloaded");
    }

    #[tokio::test(start_paused = true)]
    async fn a_persona_that_cannot_be_read_changes_nothing() {
        let mut rig = Rig::build(4, Err("no such file".into()), |_| {});
        rig.prompt("one").await;
        let mut a = rig.sub(1).await;
        a.answer("1").await;
        rig.settle().await;
        rig.send(AgentInput::SetSystemPrompt("s".into())).await;
        assert_eq!(rig.shown().await[1], "[error] no such file");
        rig.prompt("two").await;
        assert_eq!(a.run().await.1, "two");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_start_is_reported_and_the_next_prompt_goes_on() {
        let mut rig = Rig::new(1);
        rig.prompt("one").await;
        rig.prompt("two").await;
        let fake = rig.born.recv().await.unwrap();
        let _ = fake.ready.send(Err("no key".into()));
        let mut b = rig.sub(2).await;
        let (_, text) = b.run().await;
        assert!(text.contains("result=\"failed\">error: the sub-agent did not start: no key"));
        assert!(text.ends_with("two"));
        let shown = rig.shown().await;
        assert!(shown[1].starts_with("[failed] main-1"), "{shown:?}");
        assert!(shown[1].contains("one\nthe sub-agent did not start: no key"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_sub_agent_is_reported_and_its_prompt_not_repeated() {
        let mut rig = Rig::new(1);
        rig.prompt("one").await;
        rig.prompt("two").await;
        let mut a = rig.sub(1).await;
        a.run().await;
        drop(a);
        let mut b = rig.sub(2).await;
        assert!(b.run().await.1.ends_with("\n\ntwo"));
        let shown = rig.shown().await;
        assert!(shown[1].contains(LOST), "{shown:?}");
        assert_eq!(rig.ended(), [1], "its process is seen to");

        // The same with nothing to do: only a line, and nothing fails.
        b.done(2, TurnOutcome::Answered, "2");
        rig.shown().await;
        drop(b);
        assert!(rig.shown().await[0].starts_with("[info] main-2 has ended"));
        assert_eq!(rig.view.open_prompts(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_is_no_answer_and_keeps_the_partial_text() {
        let mut rig = Rig::new(1);
        rig.prompt("one").await;
        let mut a = rig.sub(1).await;
        let (job, _) = a.run().await;
        let message = "HTTP 500".to_string();
        a.done(job, TurnOutcome::Failed { message }, "half");
        let shown = rig.shown().await;
        assert!(shown[0].starts_with("[failed] main-1"));
        assert!(shown[0].ends_with("one\nHTTP 500\npartial answer:\nhalf"));
        rig.prompt("two").await;
        assert_eq!(a.run().await.1, "two", "it is reused");
    }

    #[tokio::test(start_paused = true)]
    async fn esc_drops_what_waits_and_takes_the_latest_users_prompt_first() {
        let mut rig = Rig::new(3);
        let peer = AgentId::new();
        rig.prompt("one").await;
        rig.prompt("two").await;
        rig.peer(&peer, "theirs").await;
        rig.prompt("three").await;
        rig.send(AgentInput::ClearHistory).await;
        let mut subs = [rig.sub(1).await, rig.sub(2).await, rig.sub(3).await];
        for sub in &mut subs {
            sub.run().await;
        }
        rig.shown().await;

        rig.send(AgentInput::Cancel).await;
        assert_eq!(
            rig.shown().await,
            [
                "[info] 2 queued lines dropped (still in the input history)",
                "[info] cancelling main-2"
            ]
        );
        assert_eq!(subs[1].from_main.try_recv(), Ok(ToSub::Cancel { job: 2 }));
        rig.send(AgentInput::Cancel).await;
        assert_eq!(rig.shown().await, ["[info] cancelling main-1"]);
        rig.send(AgentInput::Cancel).await;
        assert!(rig.shown().await[0].contains("main-2 is still stopping"));
        assert!(nothing(&mut subs[2]), "the peer's prompt is not next yet");

        subs[1].done(2, TurnOutcome::Cancelled, "");
        subs[0].done(1, TurnOutcome::Cancelled, "half");
        let shown = rig.shown().await;
        assert_eq!(shown[0], "[info] main-2: cancelled by user · two");
        assert!(shown[1].ends_with("partial answer:\nhalf"));
        rig.send(AgentInput::Cancel).await;
        assert_eq!(rig.shown().await, ["[info] cancelling main-3"]);
        subs[2].done(3, TurnOutcome::Cancelled, "");
        rig.shown().await;
        rig.send(AgentInput::Cancel).await;
        assert_eq!(rig.shown().await, ["[info] nothing to cancel"]);
        assert_eq!(rig.view.open_prompts(), 0);
        assert!(rig.ended().is_empty(), "all of them stay usable");
    }

    #[tokio::test(start_paused = true)]
    async fn a_prompt_is_cancelled_before_its_sub_agent_is_ready() {
        let mut rig = Rig::new(1);
        rig.prompt("one").await;
        let fake = rig.born.recv().await.unwrap();
        rig.send(AgentInput::Cancel).await;
        assert_eq!(
            rig.shown().await,
            ["[info] main-1: cancelled by user · one"]
        );
        assert!(fake.ready.is_closed(), "the start is given up");
        rig.prompt("two").await;
        assert!(rig.sub(2).await.run().await.1.ends_with("two"));
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_that_crosses_the_cancellation_counts() {
        let mut rig = Rig::new(1);
        rig.prompt("one").await;
        let mut a = rig.sub(1).await;
        let (job, _) = a.run().await;
        rig.send(AgentInput::Cancel).await;
        a.done(job, TurnOutcome::Answered, "just in time");
        assert!(rig.shown().await[1].ends_with("just in time"));
        // And the time limit is off.
        tokio::time::sleep(CANCEL_LIMIT * 2).await;
        assert!(rig.shown().await.is_empty() && rig.ended().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn one_that_does_not_stop_is_ended() {
        let mut rig = Rig::new(1);
        rig.prompt("one").await;
        rig.prompt("kept?").await;
        let mut a = rig.sub(13).await;
        a.run().await;
        rig.send(AgentInput::Cancel).await;
        rig.shown().await;
        rig.prompt("two").await;
        tokio::time::sleep(CANCEL_LIMIT - Duration::from_millis(100)).await;
        assert_eq!(rig.shown().await, ["[queued] two"]);
        assert!(rig.ended().is_empty());
        let mut b = rig.sub(2).await;
        assert!(b.run().await.1.ends_with("two"));
        let shown = rig.shown().await;
        assert_eq!(shown[0], "[info] main-1: cancelled by user · one");
        assert!(shown[1].contains("did not stop within 10 s"));
        assert_eq!(shown[2], "[error] main-1 could not be ended (pid 13)");
    }

    #[tokio::test(start_paused = true)]
    async fn a_backend_with_a_session_of_its_own_is_replaced_after_a_cancel() {
        let mut rig = Rig::with(1, |setup| setup.reuse_after_cancel = false);
        rig.prompt("one").await;
        let mut a = rig.sub(1).await;
        let (job, _) = a.run().await;
        rig.send(AgentInput::Cancel).await;
        a.done(job, TurnOutcome::Cancelled, "");
        rig.prompt("two").await;
        assert!(rig.sub(2).await.run().await.1.ends_with("two"));
        assert_eq!(rig.ended(), [1]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_user_decides_unless_a_rule_or_auto_does() {
        let config = crate::config::PermissionsConfig {
            allow: vec!["bash(ls:*)".into()],
            deny: vec!["bash(rm:*)".into()],
            ..Default::default()
        };
        let rules = Arc::new(Ruleset::from_config(&config));
        let mut rig = Rig::with(1, |setup| setup.permissions = rules);
        rig.prompt("one").await;
        let mut a = rig.sub(1).await;
        let (job, _) = a.run().await;
        let answer = |request, approved| Some(ToSub::Answer { request, approved });

        a.ask(1, job, "rm x");
        assert_eq!(a.from_main.recv().await, answer(1, false));
        a.ask(2, job, "ls");
        assert_eq!(a.from_main.recv().await, answer(2, true));
        let shown = rig.shown().await;
        assert!(shown[0].contains("main-1: bash denied by permission rule"));
        assert!(shown[1].starts_with("[tool-call] main-1 bash {"));

        for (request, verdict, approved) in [(3, Verdict::Yes, true), (4, Verdict::No, false)] {
            a.ask(request, job, "make");
            let question = rig.approvals.recv().await.unwrap();
            assert_eq!(question.asker.as_deref(), Some("main-1"));
            assert!(rig.rows()[0].contains("waiting for approval") || request == 3);
            question.response.send(verdict).unwrap();
            assert_eq!(a.from_main.recv().await, answer(request, approved));
        }
        // An answer channel that is dropped is no yes.
        a.ask(5, job, "make");
        drop(rig.approvals.recv().await);
        assert_eq!(a.from_main.recv().await, answer(5, false));

        rig.auto.store(true, Ordering::SeqCst);
        a.ask(6, job, "make");
        assert_eq!(a.from_main.recv().await, answer(6, true));
        a.ask(7, job, "rm x");
        assert_eq!(a.from_main.recv().await, answer(7, false), "deny is final");
        a.ask(8, job + 1, "ls");
        assert_eq!(a.from_main.recv().await, answer(8, false), "not its job");
        assert!(rig.approvals.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn esc_at_a_question_cancels_the_one_that_asked() {
        let mut rig = Rig::new(2);
        rig.prompt("one").await;
        rig.prompt("two").await;
        rig.prompt("three").await;
        let (mut a, mut b) = (rig.sub(1).await, rig.sub(2).await);
        let (job, _) = a.run().await;
        b.run().await;
        a.ask(1, job, "make");
        let question = rig.approvals.recv().await.unwrap();
        question.response.send(Verdict::Cancel).unwrap();
        assert_eq!(a.from_main.recv().await, Some(ToSub::Cancel { job }));
        assert!(nothing(&mut b));
        // One more question from it needs nobody.
        a.ask(2, job, "make");
        let refused = ToSub::Answer {
            request: 2,
            approved: false,
        };
        assert_eq!(a.from_main.recv().await, Some(refused));
        a.done(job, TurnOutcome::Cancelled, "");
        assert!(a.run().await.1.ends_with("three"), "what waits is kept");
    }

    #[tokio::test(start_paused = true)]
    async fn a_question_is_withdrawn_with_its_prompt() {
        let mut rig = Rig::new(1);
        rig.prompt("one").await;
        let mut a = rig.sub(1).await;
        let (job, _) = a.run().await;
        a.ask(1, job, "make");
        let question = rig.approvals.recv().await.unwrap();
        drop(a);
        rig.settle().await;
        assert!(question.response.is_closed());
        assert!(rig.shown().await[0].contains(LOST));
    }

    #[tokio::test(start_paused = true)]
    async fn an_own_sub_agent_gives_the_main_agent_no_work() {
        let mut rig = Rig::new(4);
        rig.prompt("one").await;
        let mut a = rig.sub(1).await;
        a.run().await;
        rig.peer(&a.id.clone(), "do it for me").await;
        assert!(rig.shown().await[0].contains("was refused"));
        assert!(rig.none_born());
        assert_eq!(rig.view.open_prompts(), 1);
    }

    #[tokio::test]
    async fn a_peer_gets_the_answer_with_its_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("reply.sock");
        let mut server = IpcServer::bind(socket.clone()).await.unwrap();
        let mut replies = server.take_rx().unwrap();
        let mut rig = Rig::new(1);
        for text in ["fails", "never runs"] {
            rig.send(AgentInput::PeerPrompt {
                from: AgentId::new(),
                from_name: Some("kid".into()),
                text: text.into(),
                reply_to: Some(socket.clone()),
            })
            .await;
        }
        let mut a = rig.sub(1).await;
        let (job, text) = a.run().await;
        assert!(text.starts_with("[peer prompt from kid (agent-"));
        let message = "HTTP 500".to_string();
        let failed = TurnOutcome::Failed { message };
        a.done(job, failed.clone(), "");
        a.run().await;
        // The session ends with the second one still open.
        rig.input = None;
        rig.task.await.unwrap();
        let mut outcomes = Vec::new();
        for _ in 0..2 {
            match replies.recv().await {
                Some(IpcMessage::PromptReply { outcome, .. }) => outcomes.extend(outcome),
                other => panic!("{other:?}"),
            }
        }
        assert!(outcomes.contains(&failed) && outcomes.contains(&TurnOutcome::Cancelled));
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_of_the_session_leaves_nobody_behind() {
        let mut rig = Rig::new(2);
        rig.prompt("one").await;
        rig.prompt("two").await;
        rig.prompt("three").await;
        let (mut a, mut b) = (rig.sub(1).await, rig.sub(2).await);
        let (job, _) = a.run().await;
        b.run().await;
        rig.shown().await;
        a.done(job, TurnOutcome::Answered, "last words");
        rig.settle().await;
        rig.input = None;
        let task = std::mem::replace(&mut rig.task, tokio::spawn(async {}));
        task.await.unwrap();
        let shown = rig.shown().await;
        assert!(shown[0].ends_with("last words"));
        assert_eq!(shown[1], "[info] 2 prompts in progress stopped");
        assert_eq!(rig.ended(), [1, 2]);
        assert!(b.from_main.recv().await.is_none(), "its link is dropped");
        assert_eq!(rig.view.open_prompts(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_note_belongs_where_it_was_entered() {
        let mut rig = Rig::new(4);
        let note = |text: &str| AgentInput::Context {
            text: text.into(),
            source: ContextSource::Shell {
                command: "ls".into(),
                status: "exit 0".into(),
            },
        };
        rig.prompt("one").await;
        rig.send(note("before")).await;
        rig.send(AgentInput::ClearHistory).await;
        rig.send(note("after")).await;
        let mut a = rig.sub(1).await;
        a.answer("1").await;
        rig.settle().await;
        rig.prompt("two").await;
        let (_, text) = rig.sub(2).await.run().await;
        assert!(text.contains("<note>after</note>") && !text.contains("before"));
    }

    #[test]
    fn members_are_told_by_their_name() {
        let id: AgentId = "agent-01ABCDWXYZ".parse().unwrap();
        let view = TeamView::new(None, &id, Vec::new());
        for (name, member) in [
            (Some("sub-wxyz-1"), true),
            (Some("sub-wxyz-12"), true),
            (Some("sub-wxyz-"), false),
            (Some("sub-wxyz-1b"), false),
            (Some("sub-other-1"), false),
            (None, false),
        ] {
            assert_eq!(view.is_member(name), member, "{name:?}");
        }
    }

    #[test]
    fn the_number_that_waits_survives_a_narrow_terminal() {
        let view = TeamView::new(Some("m"), &AgentId::new(), Vec::new());
        *view.board() = Board {
            rows: vec![BoardRow {
                name: "a-rather-long-name-1".into(),
                since: Instant::now(),
                phase: None,
            }],
            waiting: 3,
        };
        let rows = view.rows(|_| Some("tool bash".into()), 40, '*');
        assert!(rows[0].ends_with(" [3 waiting]"), "{rows:?}");
        assert!(crate::editor::str_display_width(&rows[0]) <= 40);
        let rows = view.rows(|_| Some("tool bash".into()), 100, '*');
        assert!(rows[0].contains("tool bash"));
    }
}
