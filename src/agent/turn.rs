//! One turn: requests to the provider and the tool calls they lead to, until
//! the model has nothing more to call.

use serde_json::Value;
use tokio::sync::mpsc;

use super::answer::{Answer, AnswerEnd};
use super::call::{
    cancel_tool_results, failed_tool_results, refuse_call, report_result, CallEnd, CallScope,
    BROKEN_OFF_TOOL_OUTPUT, CANCELLED_TOOL_OUTPUT,
};
use super::{Agent, AgentEvent, AgentInput, Inbox};
use crate::ai::{Message, ToolCall};
use crate::error::Result;
use crate::ipc::link::ToMain;
use crate::ipc::TurnOutcome;
use crate::log::{ConversationLog, LogEvent};
use crate::tools::ToolCtx;

/// What the turn says and reports when it ends at the limit.
pub const ITERATION_LIMIT_REACHED: &str = "max tool-use iterations reached";

impl Agent {
    /// Run one turn. `own` is its number when the user submitted it here, 0
    /// when another agent did. `inbox` is looked at for reports only. How it
    /// ended is left in `outcome`.
    pub(super) async fn process_turn(
        &mut self,
        event_tx: &mpsc::Sender<AgentEvent>,
        log: Option<&ConversationLog>,
        own: usize,
        inbox: &mut Inbox,
    ) -> Result<()> {
        // A cancellation raised while the agent was idle (e.g. `/cancel` at the
        // prompt) must not cancel this fresh turn; one aimed at this very turn
        // before it began does.
        self.cancel.begin_turn(own);
        self.outcome = TurnOutcome::Answered;
        self.cut_off.clear();
        self.provider.begin_turn();

        // Mark the turn boundary for the REPL's progress indicator. Emitted
        // before anything else of this turn (including compaction), so the
        // elapsed time it shows covers the whole turn.
        let _ = event_tx.send(AgentEvent::TurnStart).await;
        // Cancelled before it began: nothing is asked of the provider.
        if self.cancel.is_cancelled() {
            return self.finish_cancelled(event_tx, log, &[]).await;
        }
        // The peer's situation face: the registry entry's turn field is the
        // parent's read at its beat — coarse boundaries only (never per delta,
        // the stream's rate would make the writes churn). Turn start: announce
        // "working" in the registry, so the parent's peer row grows the
        // processing content. The transport is the registry seam, not an IPC
        // message: the parent already re-reads the registry every beat for
        // `live_children_states`, and the entry is what survives a peer that
        // dies mid-turn.
        crate::ipc::registry::set_turn_state(&self.registry_dir, &self.id, Some("working")).await;

        // Hybrid history-window management (opt-in `[history]`). Runs before
        // the provider call so the compacted history is what gets sent.
        if self.config.history.enabled {
            self.maybe_compact_history(event_tx).await;
        }

        // Configurable cap (config.toml: [runtime] max_tool_iterations).
        // Default raised from the historical 8 to 24 so design-then-debug
        // orchestrators (the AI conductor generates HDL, then iterates on
        // lint feedback) finish their final fs_write inside the loop.
        let max_iterations = self.config.runtime.max_tool_iterations.max(1);
        let scope = self.call_scope(event_tx, log);
        let mut iteration = 0;
        while iteration < max_iterations {
            if self.cancel.is_cancelled() {
                return self.finish_cancelled(event_tx, log, &[]).await;
            }
            // Between two requests every tool call has its result, so what peers
            // have reported meanwhile can go in.
            if iteration > 0 {
                for report in inbox.take_reports() {
                    if let AgentInput::Context { text, source } = report {
                        self.add_context(event_tx, log, text, &source).await;
                    }
                }
            }
            let mut answer = match self.ask_provider(&scope).await {
                None => return self.finish_cancelled(event_tx, log, &[]).await,
                Some(Ok(answer)) => answer,
                Some(Err(e)) => {
                    self.finish_unanswered(event_tx, log, e.to_string()).await;
                    return Ok(());
                }
            };

            iteration += 1;
            self.history.append(&mut answer.hosted);
            self.record_answer(log, &answer).await;

            // Cancelled mid-stream: the partial assistant message is kept (the
            // next prompt continues from there), but every tool call it made
            // still needs a result before the history can be sent again.
            if answer.end == AnswerEnd::Cancelled {
                return self.finish_cancelled(event_tx, log, &answer.tools).await;
            }
            self.report_cut_off(&scope, &mut answer).await;
            if answer.error.is_some() || answer.tools.is_empty() {
                self.finish_answered(event_tx, answer).await;
                return Ok(());
            }
            if self.run_tools(&scope, &answer).await? {
                return Ok(());
            }
            // Call provider again with tool results
        }
        self.outcome = TurnOutcome::Failed {
            message: ITERATION_LIMIT_REACHED.into(),
        };
        crate::ipc::registry::clear_turn_state(&self.registry_dir, &self.id).await;
        let _ = event_tx
            .send(AgentEvent::Info {
                message: ITERATION_LIMIT_REACHED.into(),
            })
            .await;
        let _ = event_tx.send(AgentEvent::Done).await;
        Ok(())
    }

    fn call_scope<'a>(
        &self,
        event_tx: &'a mpsc::Sender<AgentEvent>,
        log: Option<&'a ConversationLog>,
    ) -> CallScope<'a> {
        CallScope {
            event_tx,
            log,
            ctx: ToolCtx {
                self_id: self.id.clone(),
                group: self.group.clone(),
                registry_dir: self.registry_dir.clone(),
                config_source: self.config_source.clone(),
                event_tx: Some(event_tx.clone()),
                ancestors: self.ancestors.clone(),
                spawn_limits: crate::swarm::SpawnLimits::from(&self.config.spawn),
                spawn_exit_when_idle: self.config.spawn.exit_when_idle,
            },
        }
    }

    /// Send the history to the provider and read its answer. `None`: the
    /// turn was cancelled before it answered.
    async fn ask_provider(&self, scope: &CallScope<'_>) -> Option<Result<Answer>> {
        // Only a backend whose requests stand alone may have one dropped before
        // it answered.
        let interruptible = self.provider.turn_can_move();
        let specs = self.tools.specs();
        let opened = tokio::select! {
            biased;
            _ = self.cancel.cancelled(), if interruptible => return None,
            opened = self.provider.complete_stream(&self.history, &specs) => opened,
        };
        match opened {
            Ok(stream) => Some(Ok(self.read_answer(scope, stream).await)),
            Err(e) => Some(Err(e)),
        }
    }

    /// Record the assistant turn (with the tool calls it made) BEFORE any
    /// ToolResult is appended. A tool-only turn has empty text but must still
    /// produce an assistant message carrying `tool_calls`, otherwise the
    /// following `tool` message has no qualifying predecessor and OpenAI-shaped
    /// providers (DeepSeek via opencode) reject the next request with HTTP 400.
    async fn record_answer(&mut self, log: Option<&ConversationLog>, answer: &Answer) {
        if answer.text.is_empty() && answer.tools.is_empty() && answer.reasoning.is_empty() {
            return;
        }
        if let Some(l) = log {
            l.write(LogEvent::Assistant { text: &answer.text })
                .await
                .ok();
        }
        self.history.push(Message::Assistant {
            content: answer.text.clone(),
            tool_calls: answer
                .tools
                .iter()
                .map(|(id, name, args)| ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: args.clone(),
                })
                .collect(),
            reasoning_content: (!answer.reasoning.is_empty()).then(|| answer.reasoning.clone()),
        });
    }

    /// Tell the user that the answer was cut off. The calls in it still run;
    /// without any the turn ends here, and has failed.
    async fn report_cut_off(&mut self, scope: &CallScope<'_>, answer: &mut Answer) {
        let Some(message) = answer.cut_off.take() else {
            return;
        };
        if let Some(l) = scope.log {
            l.write(LogEvent::Error { message: &message }).await.ok();
        }
        let event = if answer.tools.is_empty() || answer.error.is_some() {
            answer.error.get_or_insert_with(|| message.clone());
            AgentEvent::Error { message }
        } else {
            self.cut_off.push(message.clone());
            if let Some(main) = &self.to_main {
                let message = message.clone();
                let _ = main.send(ToMain::CutOff { message });
            }
            AgentEvent::CutOff { message }
        };
        let _ = scope.event_tx.send(event).await;
    }

    /// Run the calls of one answer in their order. Returns whether the turn was
    /// cancelled meanwhile.
    async fn run_tools(&mut self, scope: &CallScope<'_>, answer: &Answer) -> Result<bool> {
        let (event_tx, log) = (scope.event_tx, scope.log);
        let tools = &answer.tools;
        for (at, (id, name, args)) in tools.iter().enumerate() {
            // This call and those after it, for whoever ends the turn before
            // they have a result.
            let unresolved = &tools[at..];
            if self.cancel.is_cancelled() {
                self.finish_cancelled(event_tx, log, unresolved).await?;
                return Ok(true);
            }
            let end = match answer.unreadable.get(&at) {
                Some(why) => refuse_call(scope, name, args, why).await,
                None => {
                    self.run_call(scope, name, args, std::future::pending())
                        .await
                }
            };
            let CallEnd::Finished(result) = end else {
                self.finish_cancelled(event_tx, log, unresolved).await?;
                return Ok(true);
            };
            self.history.push(Message::ToolResult {
                tool_use_id: id.clone(),
                content: result.content,
                is_error: !result.ok,
            });
        }
        Ok(false)
    }

    /// End a turn whose request the provider did not take.
    async fn finish_unanswered(
        &mut self,
        event_tx: &mpsc::Sender<AgentEvent>,
        log: Option<&ConversationLog>,
        message: String,
    ) {
        self.outcome = TurnOutcome::Failed {
            message: message.clone(),
        };
        if let Some(l) = log {
            l.write(LogEvent::Error { message: &message }).await.ok();
        }
        let _ = event_tx.send(AgentEvent::Error { message }).await;
        // Always emit a `Done` even on error, so the REPL input loop
        // does not get stuck in Pending state.
        crate::ipc::registry::clear_turn_state(&self.registry_dir, &self.id).await;
        let _ = event_tx.send(AgentEvent::Done).await;
    }

    /// End a turn with its last answer: it calls nothing, or it broke off.
    async fn finish_answered(&mut self, event_tx: &mpsc::Sender<AgentEvent>, answer: Answer) {
        if let Some(message) = answer.error {
            // The answer broke off, perhaps in the middle of its calls,
            // so none is run. They stay in the history like those of a
            // cancelled turn, and need a result for the same reason.
            self.history
                .extend(failed_tool_results(&answer.tools, BROKEN_OFF_TOOL_OUTPUT));
            self.outcome = TurnOutcome::Failed { message };
        }
        crate::ipc::registry::clear_turn_state(&self.registry_dir, &self.id).await;
        let _ = event_tx.send(AgentEvent::Done).await;
    }

    /// Close out a cancelled turn: give every tool call that never produced a
    /// result the `cancelled by user` placeholder (so the history stays a valid
    /// request), clear the registry's turn state, then emit exactly one
    /// terminal `Done` preceded by an `Info`.
    /// Never fails — the agent task stays alive for the next input.
    pub(super) async fn finish_cancelled(
        &mut self,
        event_tx: &mpsc::Sender<AgentEvent>,
        log: Option<&ConversationLog>,
        unresolved: &[(String, String, Value)],
    ) -> Result<()> {
        for (_id, name, _args) in unresolved {
            report_result(event_tx, log, name, false, CANCELLED_TOOL_OUTPUT).await;
        }
        self.history.extend(cancel_tool_results(unresolved));
        self.outcome = TurnOutcome::Cancelled;
        crate::ipc::registry::clear_turn_state(&self.registry_dir, &self.id).await;
        let _ = event_tx
            .send(AgentEvent::Info {
                message: CANCELLED_TOOL_OUTPUT.into(),
            })
            .await;
        let _ = event_tx.send(AgentEvent::Done).await;
        // The unwind has fully landed (all await points of this turn were
        // observed before this terminal). Clear the flag so the NEXT
        // dequeued prompt — a peer prompt's, typically — is not refused by
        // a cancellation the user aimed at THIS turn only: the manual
        // branch (which resets at entry) was otherwise the one path that
        // unstuck the session.
        self.cancel.reset();
        Ok(())
    }
}
