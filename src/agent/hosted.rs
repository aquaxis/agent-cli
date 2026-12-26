//! Calls of a backend that runs its own agent loop: they are run while its
//! answer is still coming in.

use std::future::Future;
use std::task::{Context, Poll};

use futures::future::BoxFuture;
use serde_json::Value;
use tokio::sync::oneshot;

use super::call::{report_result, CallEnd, CallScope, CANCELLED_TOOL_OUTPUT};
use super::{Agent, CancelToken};
use crate::ai::{HostedResult, Message, ToolCall};
use crate::log::{ConversationLog, LogEvent};
use crate::tools::ToolOutput;

/// A hosted call the backend gave up, by dropping the receiver of its answer or
/// by ending the turn, while its question was open or its tool was running.
pub(super) const WITHDRAWN_TOOL_OUTPUT: &str =
    "abandoned: the backend gave the call up before it finished";

/// The same before the call was started.
pub(super) const NOT_STARTED_TOOL_OUTPUT: &str =
    "not run: the backend gave the call up before it started";

/// A [`ProviderEvent::HostedCall`] on its way through the turn.
pub(super) struct HostedCall {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) args: Value,
    pub(super) reply: oneshot::Sender<HostedResult>,
    /// What the model wrote and thought between the call before and this one.
    pub(super) text: String,
    pub(super) reasoning: String,
}

impl HostedCall {
    /// Record the text so far together with the call. A result has to follow.
    pub(super) async fn record(
        &mut self,
        history: &mut Vec<Message>,
        log: Option<&ConversationLog>,
    ) {
        if let Some(l) = log.filter(|_| !self.text.is_empty()) {
            l.write(LogEvent::Assistant { text: &self.text }).await.ok();
        }
        let reasoning = std::mem::take(&mut self.reasoning);
        history.push(Message::Assistant {
            content: std::mem::take(&mut self.text),
            tool_calls: vec![ToolCall {
                id: self.id.clone(),
                name: self.name.clone(),
                arguments: self.args.clone(),
            }],
            reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
        });
    }

    pub(super) fn result(&self, output: &ToolOutput) -> Message {
        Message::ToolResult {
            tool_use_id: self.id.clone(),
            content: output.content.clone(),
            is_error: !output.ok,
        }
    }
}

/// The hosted call that is being worked on, if any.
///
/// Its future may stop anywhere, also while it holds the log's lock or stands
/// first in the line for the event channel. Whoever then awaits the same thing
/// without polling it waits for ever, so everything the turn awaits while a
/// call may be open goes through [`alongside`](Self::alongside).
#[derive(Default)]
pub(super) struct OpenHosted<'a> {
    running: Option<BoxFuture<'a, (HostedCall, ToolOutput)>>,
    /// The end of the call, until it is collected.
    ended: Option<(HostedCall, ToolOutput)>,
}

impl<'a> OpenHosted<'a> {
    pub(super) fn start(
        &mut self,
        call: impl Future<Output = (HostedCall, ToolOutput)> + Send + 'a,
    ) {
        self.running = Some(Box::pin(call));
    }

    pub(super) fn is_open(&self) -> bool {
        self.running.is_some() || self.ended.is_some()
    }

    fn poll_call(&mut self, cx: &mut Context<'_>) {
        if let Some(Poll::Ready(end)) = self.running.as_mut().map(|call| call.as_mut().poll(cx)) {
            self.running = None;
            self.ended = Some(end);
        }
    }

    /// Await `work` while the call goes on.
    pub(super) async fn alongside<T>(&mut self, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        std::future::poll_fn(|cx| {
            self.poll_call(cx);
            work.as_mut().poll(cx)
        })
        .await
    }

    /// The end of the call; never, if there is none. Dropping this future loses
    /// nothing.
    pub(super) async fn finished(&mut self) -> (HostedCall, ToolOutput) {
        std::future::poll_fn(|cx| {
            self.poll_call(cx);
            self.ended.take().map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }
}

impl Agent {
    /// Run a call of a backend that has its own agent loop. It is given up when
    /// the backend drops the receiver of the answer or `stream_over` is raised.
    pub(super) async fn run_hosted(
        &self,
        scope: &CallScope<'_>,
        mut call: HostedCall,
        stream_over: &CancelToken,
    ) -> (HostedCall, ToolOutput) {
        let reply = &mut call.reply;
        let withdrawn = async {
            tokio::select! {
                _ = reply.closed() => {}
                _ = stream_over.cancelled() => {}
            }
        };
        let end = self
            .run_call(scope, &call.name, &call.args, withdrawn)
            .await;
        let given_up = match end {
            CallEnd::Finished(output) => {
                // The model goes on in the same turn, perhaps for minutes.
                crate::ipc::registry::set_turn_state(&self.registry_dir, &self.id, Some("working"))
                    .await;
                return (call, output);
            }
            CallEnd::Withdrawn => WITHDRAWN_TOOL_OUTPUT,
            CallEnd::Cancelled => CANCELLED_TOOL_OUTPUT,
        };
        report_result(scope.event_tx, scope.log, &call.name, false, given_up).await;
        (call, ToolOutput::err(given_up))
    }
}
