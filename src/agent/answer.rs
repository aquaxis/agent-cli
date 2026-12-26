//! Reading one answer of the provider, and running the hosted calls in it.

use std::collections::{HashMap, VecDeque};

use futures::stream::StreamExt;
use serde_json::Value;

use super::call::{CallScope, CANCELLED_TOOL_OUTPUT};
use super::hosted::{HostedCall, OpenHosted, NOT_STARTED_TOOL_OUTPUT};
use super::{Agent, AgentEvent, CancelToken};
use crate::ai::{EventStream, HostedResult, Message, ProviderEvent};
use crate::log::LogEvent;
use crate::tools::ToolOutput;

/// Why the reading of an answer ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum AnswerEnd {
    /// The provider has nothing more to say.
    #[default]
    Over,
    Cancelled,
}

/// One answer of the provider, as far as it came.
#[derive(Default)]
pub(super) struct Answer {
    pub(super) end: AnswerEnd,
    /// What the model wrote and thought after its last hosted call.
    pub(super) text: String,
    pub(super) reasoning: String,
    /// The calls that are left to the agent.
    pub(super) tools: Vec<(String, String, Value)>,
    /// The result of those that cannot be run, by their place in `tools`.
    pub(super) unreadable: HashMap<usize, String>,
    /// The first one is the cause; what follows it is a consequence.
    pub(super) error: Option<String>,
    /// Why the answer is not complete although nothing failed.
    pub(super) cut_off: Option<String>,
    /// What the hosted calls add to the history.
    pub(super) hosted: Vec<Message>,
    /// Hosted calls that have not been started.
    waiting: VecDeque<HostedCall>,
}

impl Agent {
    /// Read the answer to its end, or until the turn is cancelled.
    /// What is shown and logged of it on the way is done here; the history is
    /// the caller's.
    pub(super) async fn read_answer(
        &self,
        scope: &CallScope<'_>,
        mut stream: EventStream<'_>,
    ) -> Answer {
        let mut answer = Answer::default();
        // Calls of a backend that runs its own agent loop. They run while
        // the stream goes on, one at a time, because a sub-agent's link
        // holds one open question. `open` borrows the agent, so what they
        // add to the history is kept in `answer.hosted` until the stream has
        // ended.
        let stream_over = CancelToken::default();
        let mut open = OpenHosted::default();

        loop {
            self.start_waiting(scope, &stream_over, &mut answer, &mut open)
                .await;
            // `biased` so a raised cancellation wins over an already-ready
            // chunk; on cancel the stream is dropped, ending the response
            // body read.
            let ev = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => {
                    answer.end = AnswerEnd::Cancelled;
                    break;
                }
                // Before the stream, so that a call that has finished is
                // not taken for one the end of the stream cut off.
                (call, output) = open.finished(), if open.is_open() => {
                    answer.hosted.push(call.result(&output));
                    // The backend may have lost interest meanwhile.
                    let _ = call.reply.send(HostedResult {
                        content: output.content,
                        is_error: !output.ok,
                    });
                    continue;
                }
                ev = stream.next() => match ev {
                    Some(ev) => ev,
                    None => break,
                },
            };
            // An open call goes on meanwhile; see `OpenHosted`.
            if open.alongside(answer.take_in(scope, ev)).await {
                break;
            }
        }
        // The stream is over, so nobody waits for a hosted call any more. The
        // open one is told and says how far it got; its answer is dropped.
        let cancelled = answer.end == AnswerEnd::Cancelled;
        if !cancelled {
            stream_over.cancel();
        }
        if open.is_open() {
            let (call, output) = open.finished().await;
            answer.hosted.push(call.result(&output));
        }
        for mut call in std::mem::take(&mut answer.waiting) {
            call.record(&mut answer.hosted, scope.log).await;
            answer
                .hosted
                .push(call.result(&ToolOutput::err(if cancelled {
                    CANCELLED_TOOL_OUTPUT
                } else {
                    NOT_STARTED_TOOL_OUTPUT
                })));
        }
        drop(open);
        // End the response body read when the drain was cut short by a
        // cancellation.
        drop(stream);
        answer
    }

    /// Start the next hosted call, unless one is open already.
    async fn start_waiting<'a>(
        &'a self,
        scope: &'a CallScope<'a>,
        stream_over: &'a CancelToken,
        answer: &mut Answer,
        open: &mut OpenHosted<'a>,
    ) {
        while !open.is_open() && !self.cancel.is_cancelled() {
            let Some(mut call) = answer.waiting.pop_front() else {
                break;
            };
            call.record(&mut answer.hosted, scope.log).await;
            if call.reply.is_closed() {
                answer
                    .hosted
                    .push(call.result(&ToolOutput::err(NOT_STARTED_TOOL_OUTPUT)));
                continue;
            }
            open.start(self.run_hosted(scope, call, stream_over));
        }
    }
}

impl Answer {
    /// Take one event of the stream in. Returns whether it was the last.
    async fn take_in(&mut self, scope: &CallScope<'_>, ev: ProviderEvent) -> bool {
        match ev {
            ProviderEvent::Thinking { text } => {
                if let Some(l) = scope.log {
                    l.write(LogEvent::Thinking { text: &text }).await.ok();
                }
                // Accumulate before the send moves `text`. Stored on
                // the assistant message and echoed back next request
                // (DeepSeek thinking mode requires it).
                self.reasoning.push_str(&text);
                let _ = scope.event_tx.send(AgentEvent::Thinking { text }).await;
            }
            ProviderEvent::Text { delta } => {
                self.text.push_str(&delta);
                let _ = scope.event_tx.send(AgentEvent::Text { delta }).await;
            }
            ProviderEvent::ToolUse { id, name, args } => {
                self.tools.push((id, name, or_empty(args)));
            }
            ProviderEvent::UnreadableCall { id, name, error } => {
                let why = format!("arguments are not valid JSON: {error}; the tool was not run");
                self.unreadable.insert(self.tools.len(), why);
                // An object, because every backend can send that back.
                self.tools.push((id, name, serde_json::json!({})));
            }
            ProviderEvent::HostedCall { name, args, reply } => {
                self.waiting.push_back(HostedCall {
                    id: format!("hosted-{}", ulid::Ulid::new()),
                    name,
                    args: or_empty(args),
                    reply,
                    text: std::mem::take(&mut self.text),
                    reasoning: std::mem::take(&mut self.reasoning),
                });
            }
            ProviderEvent::CutOff { message } => self.cut_off = Some(message),
            ProviderEvent::Error { message } => {
                self.error.get_or_insert_with(|| message.clone());
                if let Some(l) = scope.log {
                    l.write(LogEvent::Error { message: &message }).await.ok();
                }
                let _ = scope.event_tx.send(AgentEvent::Error { message }).await;
            }
            ProviderEvent::Done => return true,
        }
        false
    }
}

/// `null` is how some models call a tool without arguments.
fn or_empty(args: Value) -> Value {
    if args.is_null() {
        serde_json::json!({})
    } else {
        args
    }
}
