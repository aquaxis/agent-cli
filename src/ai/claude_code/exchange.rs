//! The reading side of a turn, with the calls of agent-cli's tools in it.

use std::collections::VecDeque;

use serde_json::Value;
use tokio::sync::oneshot;

use super::child::{ChildParts, Input};
use super::lines::{map_line, map_value, server_notice, LineState};
use super::settings::Settings;
use super::Notices;
use crate::ai::cli_child::{first_reply, TurnClock};
use crate::ai::hosted::{Cancelled, Control, Offer, PendingCall, SeenCalls, REPEATED};
use crate::ai::{HostedResult, ProviderEvent};

/// A call Claude Code waits for, and where its result will arrive.
pub(super) struct OpenCall {
    pub(super) call: PendingCall,
    reply: oneshot::Receiver<HostedResult>,
}

/// What happens next in a turn.
pub(super) enum Next {
    Event(ProviderEvent),
    /// The `result` line, with its events up to `Done`.
    Finished(Vec<ProviderEvent>),
    TimedOut,
    ReadFailed(std::io::Error),
    /// The output ended without a result.
    Ended,
}

/// The reading side of one turn: ordinary lines become events, requests are
/// answered, calls are passed on and their results sent back.
pub(super) struct Exchange<'a> {
    pub(super) offer: Offer,
    notices: &'a Notices,
    partial: bool,
    pub(super) lines: LineState,
    clock: TurnClock,
    pub(super) open: Vec<OpenCall>,
    ready: VecDeque<ProviderEvent>,
}

impl<'a> Exchange<'a> {
    pub(super) fn new(offer: Offer, notices: &'a Notices, settings: &Settings) -> Self {
        Self {
            offer,
            notices,
            partial: settings.partial_messages(),
            lines: LineState::default(),
            clock: TurnClock::start(settings.turn_timeout),
            open: Vec::new(),
            ready: VecDeque::new(),
        }
    }

    pub(super) async fn next(&mut self, parts: &mut ChildParts) -> Next {
        loop {
            if let Some(ev) = self.ready.pop_front() {
                return Next::Event(ev);
            }
            let line = tokio::select! {
                biased;
                (i, result) = first_reply(&mut self.open, |open| &mut open.reply), if !self.open.is_empty() => {
                    let call = self.open.remove(i).call;
                    self.tick();
                    parts.input.send(match result {
                        Some(r) => call.answer(&r.content, r.is_error),
                        None => call.answer("not run", true),
                    });
                    continue;
                }
                line = parts.stdout.next_line() => line,
                _ = self.clock.expired() => return Next::TimedOut,
            };
            let line = match line {
                Ok(Some(line)) => line,
                Ok(None) => return Next::Ended,
                Err(e) => return Next::ReadFailed(e),
            };
            if let Some(finished) = self.take_line(&line, &parts.input, &mut parts.seen) {
                return Next::Finished(finished);
            }
        }
    }

    /// Handle one line; `Some` holds the events of the `result` line.
    fn take_line(
        &mut self,
        line: &str,
        input: &Input,
        seen: &mut SeenCalls,
    ) -> Option<Vec<ProviderEvent>> {
        let parsed = serde_json::from_str::<Value>(line.trim()).ok();
        match parsed.as_ref().and_then(|v| self.offer.claude_line(v)) {
            Some(control) => {
                self.control(control, input, seen);
                return None;
            }
            None if !self.offer.is_empty() => {
                if let Some(notice) = parsed.as_ref().and_then(server_notice) {
                    self.notices.tell(notice);
                }
            }
            None => {}
        }
        let outcome = match &parsed {
            Some(v) => map_value(v, &mut self.lines, self.partial),
            // An empty line, or one that is not JSON.
            None => map_line(line, &mut self.lines, self.partial),
        };
        if outcome.turn_done {
            return Some(outcome.events);
        }
        self.ready.extend(outcome.events);
        None
    }

    fn control(&mut self, control: Control, input: &Input, seen: &mut SeenCalls) {
        match control {
            Control::Answer(answer) => input.send(answer),
            Control::Call(call) => {
                if !seen.first_request(call.request_id()) {
                    // While the first one is open, its answer serves both.
                    let id = Cancelled::Request(call.request_id().clone());
                    if !self.open.iter().any(|open| open.call.is(&id)) {
                        input.send(call.answer(REPEATED, true));
                    }
                    return;
                }
                if !seen.first_message(&call) {
                    input.send(call.answer(REPEATED, true));
                    return;
                }
                let (reply, receiver) = oneshot::channel();
                self.ready.push_back(ProviderEvent::HostedCall {
                    name: call.tool.name.clone(),
                    args: call.tool.args.clone(),
                    reply,
                });
                self.open.push(OpenCall {
                    call,
                    reply: receiver,
                });
                self.tick();
            }
            Control::Cancel { call, answer } => {
                self.withdraw(&call);
                if let Some(answer) = answer {
                    input.send(answer);
                }
            }
            Control::Unanswerable => {
                tracing::debug!(target: "agent_cli::ai::claude_code", "control request without an id ignored");
            }
        }
    }

    /// Dropping the receiver closes the question or abandons the tool.
    fn withdraw(&mut self, cancelled: &Cancelled) {
        self.open.retain(|open| !open.call.is(cancelled));
        self.tick();
    }

    /// Stop the clock while a call is open.
    fn tick(&mut self) {
        if self.open.is_empty() {
            self.clock.go_on();
        } else {
            self.clock.stop();
        }
    }
}
