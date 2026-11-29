use std::{convert::Infallible, sync::Arc, time::Duration};

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse as _, Response, Sse, sse::Event},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use super::{SnapshotStamp, WebState, cookie, read_status};

const EVENT_QUEUE_CAPACITY: usize = 8;
pub(super) const EVENT_CHANNEL_CAPACITY: usize = EVENT_QUEUE_CAPACITY + 1;
pub(super) const POLL_INTERVAL: Duration = Duration::from_secs(1);
pub(super) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

struct EventProducer {
    state: WebState,
    bearer: String,
    cursor: EventCursor,
    sender: mpsc::Sender<Result<Event, Infallible>>,
    _permit: OwnedSemaphorePermit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SnapshotChange {
    Unchanged,
    Consecutive,
    Resync,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EventCursor {
    pub(super) revision: u64,
    pub(super) view_sequence: u64,
    pub(super) boot_id: String,
}

#[derive(Deserialize)]
pub(crate) struct EventsQuery {
    since: u64,
    #[serde(default)]
    view_sequence: Option<u64>,
    #[serde(default)]
    boot_id: Option<String>,
}

pub(crate) async fn events(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Response {
    let Some(bearer) = cookie(&state, &headers).map(str::to_owned) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(failure) = state.auth.validate(&bearer).await {
        return read_status(failure).into_response();
    }
    let Ok(permit) = Arc::clone(&state.event_connections).try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    // The first frame follows the same rule as every later one: a revocation committed while
    // the baseline was read ends the stream before anything is sent.
    let baseline = match authenticated_stamp(&state.auth, &bearer, fetch_stamp(&state)).await {
        Ok(baseline) => baseline,
        // A session-check failure keeps its own status, as at the first check; an unavailable
        // projection is already 503.
        Err(status) => return status.into_response(),
    };
    let (sender, receiver) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    let boot_matches = query
        .boot_id
        .as_deref()
        .is_none_or(|boot_id| boot_id == baseline.boot_id);
    let view_matches = query
        .view_sequence
        .is_none_or(|view_sequence| view_sequence == baseline.view_sequence);
    if baseline.revision == query.since && view_matches && boot_matches {
        tokio::spawn(
            EventProducer {
                state,
                bearer,
                cursor: EventCursor {
                    revision: baseline.revision,
                    view_sequence: baseline.view_sequence,
                    boot_id: baseline.boot_id,
                },
                sender,
                _permit: permit,
            }
            .run(),
        );
    } else {
        let _result = sender.try_send(Ok(resync_event(baseline.revision)));
    }
    Sse::new(ReceiverStream::new(receiver)).into_response()
}

impl EventProducer {
    async fn run(mut self) {
        let mut interval = poll_interval();
        let mut last_frame = tokio::time::Instant::now();
        loop {
            if !wait_for_poll(&self.sender, &mut interval).await {
                return;
            }
            let current =
                authenticated_stamp(&self.state.auth, &self.bearer, fetch_stamp(&self.state)).await;
            let current = match current {
                Ok(current) => current,
                Err(StatusCode::UNAUTHORIZED) => return,
                Err(_) => {
                    let _result = self.sender.try_send(Ok(resync_event(self.cursor.revision)));
                    return;
                }
            };
            let changed = self.cursor.classify(&current) != SnapshotChange::Unchanged;
            if !self.cursor.emit(&self.sender, &current) {
                return;
            }
            if changed {
                last_frame = tokio::time::Instant::now();
            } else if !emit_heartbeat_if_due(&self.sender, &mut last_frame) {
                return;
            }
        }
    }
}

impl EventCursor {
    pub(super) fn classify(&self, current: &SnapshotStamp) -> SnapshotChange {
        if current.boot_id != self.boot_id || current.view_sequence < self.view_sequence {
            SnapshotChange::Resync
        } else if current.revision == self.revision && current.view_sequence == self.view_sequence {
            SnapshotChange::Unchanged
        } else if self.revision.checked_add(1) == Some(current.revision)
            || (current.revision == self.revision && current.view_sequence > self.view_sequence)
        {
            SnapshotChange::Consecutive
        } else {
            SnapshotChange::Resync
        }
    }

    pub(super) fn emit(
        &mut self,
        sender: &mpsc::Sender<Result<Event, Infallible>>,
        current: &SnapshotStamp,
    ) -> bool {
        match self.classify(current) {
            SnapshotChange::Unchanged => return true,
            SnapshotChange::Resync => {
                let _result = sender.try_send(Ok(resync_event(current.revision)));
                return false;
            }
            SnapshotChange::Consecutive => {}
        }
        if sender.capacity() <= 1 {
            let _result = sender.try_send(Ok(resync_event(current.revision)));
            return false;
        }
        let payload =
            json!({"type": "snapshot_invalidated", "revision": current.revision, "changed": {}});
        if sender
            .try_send(Ok(Event::default()
                .id(current.revision.to_string())
                .data(payload.to_string())))
            .is_err()
        {
            return false;
        }
        self.revision = current.revision;
        self.view_sequence = current.view_sequence;
        true
    }
}

pub(super) fn poll_interval() -> tokio::time::Interval {
    tokio::time::interval_at(tokio::time::Instant::now() + POLL_INTERVAL, POLL_INTERVAL)
}

pub(super) async fn wait_for_poll(
    sender: &mpsc::Sender<Result<Event, Infallible>>,
    interval: &mut tokio::time::Interval,
) -> bool {
    tokio::select! {
        biased;
        () = sender.closed() => false,
        _ = interval.tick() => true,
    }
}

pub(super) fn emit_heartbeat_if_due(
    sender: &mpsc::Sender<Result<Event, Infallible>>,
    last_frame: &mut tokio::time::Instant,
) -> bool {
    if last_frame.elapsed() < HEARTBEAT_INTERVAL || sender.capacity() < EVENT_CHANNEL_CAPACITY {
        return true;
    }
    if sender.try_send(Ok(heartbeat_event())).is_err() {
        return false;
    }
    *last_frame = tokio::time::Instant::now();
    true
}

fn heartbeat_event() -> Event {
    Event::default().event("heartbeat").data("{}")
}

fn resync_event(revision: u64) -> Event {
    Event::default()
        .event("resync-required")
        .data(json!({"revision": revision}).to_string())
}

async fn fetch_stamp(state: &WebState) -> Result<SnapshotStamp, StatusCode> {
    let runtime = state
        .runtime
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let response = crate::web::gateway::call(runtime, &crate::api::Command::snapshot_stamp())
        .await
        .map_err(|()| StatusCode::SERVICE_UNAVAILABLE)?;
    let value: Value =
        serde_json::from_slice(&response).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let payload = value
        .pointer("/result/payload")
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(SnapshotStamp {
        revision: payload
            .get("revision")
            .and_then(Value::as_u64)
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?,
        view_sequence: payload
            .get("view_sequence")
            .and_then(Value::as_u64)
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?,
        boot_id: payload
            .get("runtime_boot_id")
            .and_then(Value::as_str)
            .filter(|id| id.len() == 32)
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?
            .to_owned(),
    })
}

// Keep session validation and the awaited projection read in one polling step.
async fn authenticated_stamp(
    auth: &crate::web::WebAuthService,
    bearer: &str,
    fetch: impl std::future::Future<Output = Result<SnapshotStamp, StatusCode>>,
) -> Result<SnapshotStamp, StatusCode> {
    auth.validate(bearer).await.map_err(read_status)?;
    let current = fetch.await?;
    // The awaited IPC read may include a session revocation committed after the
    // initial check. Do not publish that projection under the stale admission.
    auth.validate(bearer).await.map_err(read_status)?;
    Ok(current)
}

#[cfg(test)]
#[path = "events_control_round_test.rs"]
mod control_round_tests;
#[cfg(test)]
#[path = "events_control_test.rs"]
mod control_tests;
#[cfg(test)]
#[path = "events_heartbeat_test.rs"]
mod heartbeat_tests;
#[cfg(test)]
#[path = "events_periodic_test.rs"]
mod periodic_tests;
#[cfg(test)]
#[path = "events_test.rs"]
mod tests;
