//! One tool call, from its announcement to its result.

use std::future::Future;
use std::sync::atomic::Ordering;

use serde_json::Value;
use tokio::sync::mpsc;

use super::approval::request_approval;
use super::{Agent, AgentEvent};
use crate::ai::Message;
use crate::log::{ConversationLog, LogEvent};
use crate::tools::{ToolCtx, ToolOutput};

/// Content recorded for a tool call that never produced a result because the
/// turn was cancelled.
pub(super) const CANCELLED_TOOL_OUTPUT: &str = "cancelled by user";

/// The same for a call in an answer that ended with a provider error.
pub(super) const BROKEN_OFF_TOOL_OUTPUT: &str = "not run: the answer broke off with an error";

/// One `Message::ToolResult` per tool call left unresolved by a cancellation.
///
/// An assistant message carrying `tool_calls` must be followed by a matching
/// result for every call, otherwise the next request is rejected by
/// OpenAI-shaped providers — so a cancelled turn fills the gaps itself.
pub(super) fn cancel_tool_results(unresolved: &[(String, String, Value)]) -> Vec<Message> {
    failed_tool_results(unresolved, CANCELLED_TOOL_OUTPUT)
}

pub(super) fn failed_tool_results(calls: &[(String, String, Value)], why: &str) -> Vec<Message> {
    calls
        .iter()
        .map(|(id, _name, _args)| Message::ToolResult {
            tool_use_id: id.clone(),
            content: why.to_string(),
            is_error: true,
        })
        .collect()
}

/// What every tool call of a turn needs besides its name and arguments.
pub(super) struct CallScope<'a> {
    pub(super) event_tx: &'a mpsc::Sender<AgentEvent>,
    pub(super) log: Option<&'a ConversationLog>,
    pub(super) ctx: ToolCtx,
}

/// How [`Agent::run_call`] ended.
pub(super) enum CallEnd {
    /// The call has its result, a refusal included, and it has been reported.
    Finished(ToolOutput),
    /// The turn was cancelled while the tool ran. Nothing has been reported.
    Cancelled,
    /// Nobody wants the result any more. Nothing has been reported.
    Withdrawn,
}

impl Agent {
    /// Take one tool call from its announcement to its result: `[permissions]`,
    /// approval, the run, and the events and log lines of each. The history is
    /// the caller's.
    ///
    /// `withdrawn` closes an open question and abandons a running tool.
    pub(super) async fn run_call(
        &self,
        scope: &CallScope<'_>,
        name: &str,
        args: &Value,
        withdrawn: impl Future<Output = ()>,
    ) -> CallEnd {
        tokio::pin!(withdrawn);
        // The row says which call is running: the name joins the
        // elapsed time the parent composes at its beat.
        crate::ipc::registry::set_turn_state(
            &self.registry_dir,
            &self.id,
            Some(&format!("tool {name}")),
        )
        .await;
        announce(scope, name, args).await;

        // A tool may read a list by position, and the rules look for names.
        if !args.is_object() {
            let output = ToolOutput::err("arguments are not a JSON object; the tool was not run");
            return finish_call(scope, name, output).await;
        }

        // `[permissions]` decides before approval does. A `deny` is
        // final: it is not offered to the user, and `auto_approve`
        // is never consulted, because a deny a flag can switch off is
        // not a deny. An `allow` skips the prompt; `Ask` — which is
        // what an unconfigured section always returns — falls through
        // to exactly the approval flow that was here before.
        let skip_approval = match self.permissions.decide_call(&self.registry_dir, name, args) {
            crate::permissions::Decision::Deny(rule) => {
                let output = ToolOutput::err(format!("denied by permission rule: {}", rule.raw));
                return finish_call(scope, name, output).await;
            }
            crate::permissions::Decision::Allow(rule) => {
                // Which rule skipped the prompt is the first question
                // asked when a call runs that was expected to stop.
                tracing::debug!(
                    target: "permissions",
                    tool = %name,
                    rule = %rule.raw,
                    "allowed without approval"
                );
                true
            }
            crate::permissions::Decision::Ask => false,
        };

        // In a sub-agent neither an allow rule nor auto-approval settles
        // it. It reads the configuration when it starts, perhaps long
        // after the main agent did, and a rule added meanwhile, maybe by
        // a tool, must not take effect in the middle of a session.
        let ask =
            self.to_main.is_some() || !(skip_approval || self.auto_approve.load(Ordering::SeqCst));
        if ask {
            let approved = tokio::select! {
                biased;
                // Dropping the question closes it on the screen.
                _ = &mut withdrawn => return CallEnd::Withdrawn,
                approved = request_approval(
                    self.approval_tx.as_ref(),
                    name.to_string(),
                    args.clone(),
                    &self.cancel,
                ) => approved,
            };
            if !approved {
                let output = ToolOutput::err("user denied tool execution");
                return finish_call(scope, name, output).await;
            }
        }

        let Some(tool) = self.tools.get(name) else {
            let output = ToolOutput::err(format!("tool not found: {name}"));
            return finish_call(scope, name, output).await;
        };
        let given_up = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => CallEnd::Cancelled,
            _ = &mut withdrawn => CallEnd::Withdrawn,
            r = tool.invoke(args.clone(), &scope.ctx) => {
                let output = r.unwrap_or_else(|e| ToolOutput::err(format!("tool {name} error: {e}")));
                return finish_call(scope, name, output).await;
            }
        };
        // Abandoning the invocation of `bash` or `monitor` ends its command.
        // What comes next must not meet it.
        crate::shell::commands_ended().await;
        given_up
    }
}

/// Show and log a tool call.
async fn announce(scope: &CallScope<'_>, name: &str, args: &Value) {
    let _ = scope
        .event_tx
        .send(AgentEvent::ToolCall {
            name: name.to_string(),
            args: args.clone(),
        })
        .await;
    if let Some(l) = scope.log {
        l.write(LogEvent::ToolCall { name, args }).await.ok();
    }
}

/// The whole of a call that cannot be run: it gets `why` as its result.
pub(super) async fn refuse_call(
    scope: &CallScope<'_>,
    name: &str,
    args: &Value,
    why: &str,
) -> CallEnd {
    announce(scope, name, args).await;
    finish_call(scope, name, ToolOutput::err(why)).await
}

/// Log and show the result of a tool call.
pub(super) async fn report_result(
    event_tx: &mpsc::Sender<AgentEvent>,
    log: Option<&ConversationLog>,
    name: &str,
    ok: bool,
    output: &str,
) {
    if let Some(l) = log {
        l.write(LogEvent::ToolResult { name, ok, output })
            .await
            .ok();
    }
    let _ = event_tx
        .send(AgentEvent::ToolResult {
            name: name.to_string(),
            ok,
            output: output.to_string(),
        })
        .await;
}

async fn finish_call(scope: &CallScope<'_>, name: &str, output: ToolOutput) -> CallEnd {
    report_result(scope.event_tx, scope.log, name, output.ok, &output.content).await;
    CallEnd::Finished(output)
}
