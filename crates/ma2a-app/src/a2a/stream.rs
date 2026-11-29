//! `SendStreamingMessage` and `SubscribeToTask`: one task's lifecycle as Server-Sent Events.
//!
//! A stream begins with the task, then carries a status or artifact update for each new
//! event, and closes once the task ended (or, after a message, once it waits for input).

use std::{convert::Infallible, pin::Pin};

use axum::response::{
    IntoResponse as _, Response,
    sse::{Event, KeepAlive, Sse},
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::{
    backend::{Backend, Refusal, Route, ended},
    mapping::Detail,
    rpc::{RpcError, success},
    view::{self, Served, settled},
};

#[path = "stream_update.rs"]
mod updates;
use updates::{Position, text};

/// Frames buffered for a slow client before the producer waits.
const BUFFERED: usize = 16;

/// What the stream answers and when it closes.
pub(super) struct Lifecycle {
    pub(super) id: Value,
    pub(super) method: &'static str,
    pub(super) task: String,
    /// Most history messages the first frame's task carries.
    pub(super) history: Option<usize>,
    /// Close once the task waits for input, not only once it ended.
    pub(super) until_waiting: bool,
    /// For a message to a waiting task: follow from the sequence number it was sent at,
    /// and close only on a state the task reaches after it.
    pub(super) sent_at: Option<u32>,
}

/// Everything a stream producer owns.
pub(super) struct Owned {
    pub(super) backend: Backend,
    pub(super) route: Route,
    pub(super) base: String,
}

/// Starts the stream: the task as it is now, then its updates.
pub(super) fn respond(owned: Owned, lifecycle: Lifecycle) -> Response {
    let (frames, received) = mpsc::channel::<Result<Event, Infallible>>(BUFFERED);
    tokio::spawn(async move {
        while_connected(&frames, Box::pin(produce(&owned, &lifecycle, &frames))).await;
    });
    Sse::new(ReceiverStream::new(received))
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Runs `work` until it ends or the client disconnects, whichever comes first: a target
/// that never answers the first read must not keep a disconnected client's stream alive.
async fn while_connected<T>(
    frames: &mpsc::Sender<Result<Event, Infallible>>,
    work: impl Future<Output = T>,
) {
    tokio::select! {
        biased;
        () = frames.closed() => {}
        _ended = work => {}
    }
}

/// Sends one JSON-RPC response as an event; `false` once the client is gone.
async fn send(frames: &mpsc::Sender<Result<Event, Infallible>>, response: &Value) -> bool {
    frames
        .send(Ok(Event::default().data(response.to_string())))
        .await
        .is_ok()
}

/// What a followed stream does next.
enum Next {
    Event(Value),
    Followed(Result<(), Refusal>),
    /// The client disconnected.
    Gone,
}

/// Waits for the next event, the end of the follow, or the client's disconnect, whichever
/// comes first: a quiet task must not keep a disconnected client's follow alive.
async fn next<F: Future<Output = Result<(), Refusal>>>(
    received: &mut mpsc::UnboundedReceiver<Value>,
    following: Pin<&mut F>,
    frames: &mpsc::Sender<Result<Event, Infallible>>,
) -> Next {
    tokio::select! {
        Some(event) = received.recv() => Next::Event(event),
        outcome = following => Next::Followed(outcome),
        () = frames.closed() => Next::Gone,
    }
}

async fn produce(
    owned: &Owned,
    lifecycle: &Lifecycle,
    frames: &mpsc::Sender<Result<Event, Infallible>>,
) -> Option<()> {
    let served = Served {
        backend: &owned.backend,
        route: &owned.route,
        base: &owned.base,
    };
    let (id, task) = (&lifecycle.id, lifecycle.task.as_str());
    let refused = |refusal| RpcError::refused(lifecycle.method, &refusal).response(id);
    let details = match owned.backend.details(&owned.route, task).await {
        Ok(details) => details,
        Err(refusal) => return send(frames, &refused(refusal)).await.then_some(()),
    };
    let detail = Detail {
        history: lifecycle.history,
        artifacts: true,
    };
    let finishes = if lifecycle.until_waiting {
        settled
    } else {
        ended
    };
    let current = text(&details, "/task/state").to_owned();
    let changed = details
        .pointer("/task/changed_at_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let closes_at_once = ended(&current) || (lifecycle.sent_at.is_none() && finishes(&current));
    // The first frame, the state, and the cursor all come from one snapshot, so the stream
    // neither repeats an event the frame shows nor closes on a state it does not.
    let (first, prompt) = match view::for_stream(served, &details, (detail, !closes_at_once)).await
    {
        Ok(first) => first,
        Err(refusal) => return send(frames, &refused(refusal)).await.then_some(()),
    };
    let shown = view::last_seq(&details);
    // A non-waiting remote stream has not scanned prior events yet, so its single follow replays
    // from 0 to capture any Agent prompt up to `shown` without an extra `Watch` round trip.
    let scan_from_start = matches!(owned.route, Route::Remote(..)) && current != "waiting";
    let mut position = Position::new((current, changed), finishes, (u64::from(shown), prompt));
    if scan_from_start {
        position.track_replay_prompt();
    }
    let settled_now = position.closes_at_once(lifecycle.sent_at);
    if !send(frames, &success(id, &json!({"task": first}))).await || settled_now {
        return Some(());
    }
    let after = if scan_from_start {
        0
    } else {
        lifecycle.sent_at.unwrap_or(shown)
    };
    let (events, mut received) = mpsc::unbounded_channel();
    let following = owned.backend.follow((&owned.route, (task, after)), &events);
    tokio::pin!(following);
    // Whether the task's end arrived, and the update that shows it, held back until the
    // follow confirmed that end.
    let mut end = (false, None);
    let to = (task, owned.base.as_str(), frames);
    let followed = loop {
        let event = match next(&mut received, following.as_mut(), frames).await {
            Next::Event(event) => event,
            Next::Followed(outcome) => break outcome,
            // Ending here drops the follow, which ends a remote watch with it.
            Next::Gone => return None,
        };
        if !end.0 && take((&mut position, &mut end), &event, (to, id)).await? {
            return Some(());
        }
    };
    // The task ended: whatever is still queued is its last events.
    while !end.0
        && let Ok(event) = received.try_recv()
    {
        if take((&mut position, &mut end), &event, (to, id)).await? {
            return Some(());
        }
    }
    let last = match (followed, end) {
        (Err(refusal), _) => refused(refusal),
        (Ok(()), (_, Some(update))) => success(id, &update),
        // The first frame showed a non-terminal state, so a follow ending without a terminal
        // event past `shown` contradicts it.
        (Ok(()), _) => refused(Refusal::named("internal")),
    };
    send(frames, &last).await;
    Some(())
}

/// Takes one followed event toward client `frames` of stream `id`: sends its update, or holds
/// back in `end` the one that shows the task ended, since only the follow's own end confirms
/// it. Answers whether the stream closes now, or `None` once the client is gone.
async fn take(
    (position, end): (&mut Position, &mut (bool, Option<Value>)),
    event: &Value,
    ((task, base, frames), id): (Followed<'_>, &Value),
) -> Option<bool> {
    let (update, last) = position.forward(event, (task, base));
    if last && ended(&position.current) {
        *end = (true, update);
        return Some(false);
    }
    if let Some(update) = update {
        send(frames, &success(id, &update)).await.then_some(())?;
    }
    Some(last)
}

/// The task a stream follows, the adapter's base URL, and the client's frames.
type Followed<'a> = (
    &'a str,
    &'a str,
    &'a mpsc::Sender<Result<Event, Infallible>>,
);

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "stream_remote_tests.rs"]
mod remote_tests;
