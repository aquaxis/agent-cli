//! Cancellation of a turn.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::sync::Notify;

/// Cooperative cancellation shared by the REPL input loop and the agent task.
///
/// Two kinds of request end up here. `flag` cancels the turn that is running,
/// whoever started it. `own_up_to` cancels the user's own turns by number, up
/// to and including the one it holds: the user can ask to stop a prompt before
/// the agent has started on it, and a flag alone would be cleared when that
/// turn begins. Own turns are counted from 1 in the order they were submitted;
/// the input loop, the agent and the display each count the same sequence.
///
/// `notify` wakes up an in-flight await so a cancel is noticed without waiting
/// for the next provider chunk or for a tool to return. Shared as
/// `Arc<CancelToken>`, in the same way as `Agent::auto_approve`.
#[derive(Debug, Default)]
pub struct CancelToken {
    flag: AtomicBool,
    /// The number of the running turn if it is the user's own, else 0.
    running_own: AtomicUsize,
    own_up_to: AtomicUsize,
    notify: Notify,
}

impl CancelToken {
    /// Cancel the running turn (idempotent) and wake every `cancelled()`
    /// waiter.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Cancel the user's own turns up to number `turn`, started or not.
    pub fn cancel_own(&self, turn: usize) {
        self.own_up_to.fetch_max(turn, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Whether the user's own turn number `turn` has been cancelled.
    pub fn own_cancelled(&self, turn: usize) -> bool {
        turn > 0 && turn <= self.own_up_to.load(Ordering::SeqCst)
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
            || self.own_cancelled(self.running_own.load(Ordering::SeqCst))
    }

    /// Called at the start of every turn: `own` is its number, 0 for a turn
    /// another agent asked for. Clears the flag, so a cancellation raised while
    /// the agent was idle never leaks into a later turn.
    pub fn begin_turn(&self, own: usize) {
        self.flag.store(false, Ordering::SeqCst);
        self.running_own.store(own, Ordering::SeqCst);
    }

    /// The cancelled turn has unwound.
    pub fn reset(&self) {
        self.begin_turn(0);
    }

    /// Resolve as soon as the token is cancelled. The `notified()` future is
    /// registered *before* the flag is re-checked, so a cancellation raised
    /// between the two cannot be missed.
    pub async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}
