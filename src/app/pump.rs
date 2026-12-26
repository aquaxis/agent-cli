//! The input pump: the one thread that reads the terminal's events.

use super::*;

/// A cursor-position query the input loop hands to the pump, answered on the
/// pump's own thread: `crossterm::cursor::position()` touches the same global
/// reader the pump owns, so the question must be asked from that thread rather
/// than concurrently from the loop.
pub(super) struct CursorQuery {
    pub(super) reply: oneshot::Sender<std::io::Result<(u16, u16)>>,
}

/// Events still queued with the pump between two loop runs are delivered in
/// one batch; matched to what the per-iteration drain used to read.
pub(super) const PUMP_CHANNEL_CAPACITY: usize = 256;

/// Hard bound on waiting for a cursor-position reply. The vendor's own query
/// waits up to two seconds per attempt and retries on internal errors — an
/// unbounded window on the thread that must keep accepting input — so the
/// loop-side helper caps the wait and maps expiry to the same `Err` fallback
/// the direct call had.
pub(super) const PUMP_QUERY_TIMEOUT: Duration = Duration::from_secs(3);

/// The single owner of this process's crossterm event reader.
///
/// crossterm 0.27 funnels every `event::poll`/`read` through one global
/// reader protected by a mutex; a `poll` with a timeout gives up (`Ok(false)`)
/// when the lock is taken, and `read()` takes the mutex with no timeout and
/// can then block inside the underying tty read. Having several consumers —
/// overlapping polls, or a query on another thread — is undefined by the
/// vendor: events sit unread behind a parked poll (typing lags, then never
/// registers again), and a byte stream split across concurrent readers makes
/// the parser desynchronize, garbage the current sequence, and surface the
/// fragments as typed input.
///
/// One thread polls, drains everything immediately available (the same batch
/// discipline the per-iteration drain had), and forwards each event to the
/// async loop over a bounded channel; a closed channel is the pump's own
/// termination signal. Cursor-position queries are answered here too, between
/// the pump's own poll cycles, so the singleton is touched by one thread
/// only. `position`, `poll` and `read` arrive as injectable operations — the
/// production site passes the crossterm functions; tests pass canned ones, so
/// the pump's contract is pinned without a terminal.
pub(super) fn run_input_pump<S, P, R>(
    query_rx: std::sync::mpsc::Receiver<CursorQuery>,
    event_tx: mpsc::Sender<CtEvent>,
    position: S,
    poll: P,
    read: R,
) where
    S: Fn() -> std::io::Result<(u16, u16)>,
    P: Fn(Duration) -> std::io::Result<bool>,
    R: Fn() -> std::io::Result<CtEvent>,
{
    loop {
        // Answer a pending cursor query before anything else: the loop asked
        // while a click was being handled, and it is waiting bounded — the
        // answer should not wait behind a poll cycle.
        match query_rx.try_recv() {
            Ok(query) => {
                let _ = query.reply.send(position());
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        if poll(Duration::from_millis(50)).unwrap_or(false) {
            while let Ok(ct_event) = read() {
                // The receiver going away is this pump's retirement:
                // the session that owned it is over.
                if event_tx.blocking_send(ct_event).is_err() {
                    return;
                }
                if !poll(Duration::from_millis(0)).unwrap_or(false) {
                    break;
                }
            }
        }
    }
}

/// The pump: one thread that owns every crossterm reader call of this
/// session. crossterm 0.27 funnels all of `event::poll`/`read` through a
/// single global reader whose timed `poll` returns `Ok(false)` on a lock
/// miss and whose `read()` blocks without a timeout; the per-iteration
/// `spawn_blocking` polls the input loop used to spawn could overlap each other
/// and the cursor query, which showed up exactly as the reported pair of
/// symptoms — typing that first lags and then stops registering at all,
/// and mouse reports surfacing as garbled escape-sequence-like input once
/// the shared parser desynchronizes. With one owner, none of those
/// overlaps exist by construction; the loop only receives events
/// from the channel and asks the pump for the cursor position.
///
/// Returns the way to ask, `None` if the thread could not start, and the events.
pub(super) fn spawn_input_pump() -> (
    Option<std::sync::mpsc::Sender<CursorQuery>>,
    mpsc::Receiver<CtEvent>,
) {
    let (pump_req_tx, pump_req_rx) = std::sync::mpsc::channel::<CursorQuery>();
    let (event_tx, event_rx) = mpsc::channel::<CtEvent>(PUMP_CHANNEL_CAPACITY);
    let pump = std::thread::Builder::new()
        .name("input-pump".to_string())
        .spawn(move || {
            run_input_pump(
                pump_req_rx,
                event_tx,
                crossterm::cursor::position,
                event::poll,
                event::read,
            )
        });
    match pump {
        Ok(_) => (Some(pump_req_tx), event_rx),
        Err(e) => {
            tracing::error!(target: "agent_cli::app", "failed to spawn the input pump: {e}");
            (None, event_rx)
        }
    }
}

/// Ask the pump for the physical cursor position, bounded by
/// [`PUMP_QUERY_TIMEOUT`]: expiry maps to the same `Err` fallback the direct
/// `cursor::position()` call answered with, so the click semantics behind it
/// are unchanged. A session without a pump (its thread could not be spawned)
/// answers `Err` directly, keeping the same fallback.
pub(super) async fn cursor_position_via_pump(
    query_tx: Option<&std::sync::mpsc::Sender<CursorQuery>>,
) -> std::io::Result<(u16, u16)> {
    let Some(query_tx) = query_tx else {
        return Err(std::io::Error::other("input pump is gone"));
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    let query = CursorQuery { reply: reply_tx };
    if query_tx.send(query).is_err() {
        return Err(std::io::Error::other("input pump is gone"));
    }
    match tokio::time::timeout(PUMP_QUERY_TIMEOUT, reply_rx).await {
        Ok(Ok(result)) => result,
        _ => Err(std::io::Error::other(
            "no cursor position within the query window",
        )),
    }
}
