//! Whole A2A tasks: the task's details, its history, and waiting for it to settle.

use serde_json::Value;
use tokio::sync::mpsc;

use super::{
    backend::{Backend, Refusal, Route, ended},
    mapping::{self, Detail},
};

#[path = "view_scan.rs"]
mod scan;
pub(super) use scan::WaitingPrompt;
use scan::local_events;

/// One route's Agent as the adapter serves it: where it lives and its public base URL.
#[derive(Clone, Copy, Debug)]
pub(super) struct Served<'a> {
    pub(super) backend: &'a Backend,
    pub(super) route: &'a Route,
    pub(super) base: &'a str,
}

fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// Returns whether a task in this local API state waits for nothing from the Agent: it
/// ended, or it waits for its creator's input.
pub(super) fn settled(state: &str) -> bool {
    state == "waiting" || ended(state)
}

/// The sequence number of the newest event of a task summary or details.
pub(super) fn last_seq(task: &Value) -> u32 {
    let summary = task.get("task").unwrap_or(task);
    summary
        .get("last_seq")
        .and_then(Value::as_u64)
        .and_then(|seq| u32::try_from(seq).ok())
        .unwrap_or(0)
}

/// One task as an A2A `Task`.
pub(super) async fn task(served: Served<'_>, id: &str, detail: Detail) -> Result<Value, Refusal> {
    let details = served.backend.details(served.route, id).await?;
    of(served, &details, detail).await
}

/// The task one snapshot of its details shows, as an A2A `Task`.
pub(super) async fn of(
    served: Served<'_>,
    details: &Value,
    detail: Detail,
) -> Result<Value, Refusal> {
    build(served, details, (detail, false))
        .await
        .map(|(task, _)| task)
}

/// The opening A2A `Task` for a stream and, when `track_stream_prompt` is set, any newest Agent
/// prompt (or elision) up to `last_seq` that the opening frame did not already deliver.
pub(super) async fn for_stream(
    served: Served<'_>,
    details: &Value,
    (detail, track_stream_prompt): (Detail, bool),
) -> Result<(Value, WaitingPrompt), Refusal> {
    build(served, details, (detail, track_stream_prompt)).await
}

async fn build(
    served: Served<'_>,
    details: &Value,
    (detail, track_stream_prompt): (Detail, bool),
) -> Result<(Value, WaitingPrompt), Refusal> {
    let waiting = text(details, "/task/state") == "waiting";
    // A waiting task's status shows its newest Agent message, read from its events even when
    // the caller asked for no history. A live local stream also needs the newest Agent prompt (or
    // its elision) up to `last_seq` if the opening frame did not show it, so entering `waiting`
    // delivers the question or `promptElided`.
    let (history, prompt, stream_prompt) = match served.route {
        Route::Local(_) => {
            if detail.history == Some(0) && !waiting && !track_stream_prompt {
                (Vec::new(), WaitingPrompt::Absent, WaitingPrompt::Absent)
            } else {
                let (history, scanned) = local_events(
                    served,
                    details,
                    (detail.history, waiting || track_stream_prompt),
                )
                .await?;
                let in_history = matches!(
                    &scanned,
                    WaitingPrompt::Message(message)
                        if message.get("messageId").is_some_and(|id| {
                            history.iter().any(|entry| entry.get("messageId") == Some(id))
                        })
                );
                let stream_prompt = match &scanned {
                    WaitingPrompt::Elided => WaitingPrompt::Elided,
                    WaitingPrompt::Message(_) if !waiting && !in_history => scanned.clone(),
                    _ => WaitingPrompt::Absent,
                };
                let prompt = if waiting {
                    scanned
                } else {
                    WaitingPrompt::Absent
                };
                (history, prompt, stream_prompt)
            }
        }
        Route::Remote(..) => {
            let task = text(details, "/task/task_id");
            let history = if detail.history == Some(0) {
                Vec::new()
            } else {
                ["input", "result"]
                    .into_iter()
                    .filter_map(|field| {
                        let message = details.get(field).filter(|message| !message.is_null())?;
                        Some(mapping::message(message, (task, field)))
                    })
                    .collect()
            };
            let prompt = if waiting {
                super::remote::waiting_prompt(
                    served.backend,
                    served.route,
                    (task, last_seq(details)),
                )
                .await?
                .map_or(WaitingPrompt::Absent, WaitingPrompt::Message)
            } else {
                WaitingPrompt::Absent
            };
            (history, prompt, WaitingPrompt::Absent)
        }
    };
    Ok((
        mapping::task(details, (&history, prompt.as_ref(), served.base), detail),
        stream_prompt,
    ))
}

/// Waits until a task whose summary is `summary` reaches a state `until` accepts.
///
/// With `fresh`, only a state the task reaches after `summary` counts: a message just sent
/// to a waiting task leaves its summary waiting until the Agent takes the message. The task's
/// end counts only once the follow confirmed it, as a stream shows it.
pub(super) async fn wait(
    served: Served<'_>,
    (summary, fresh): (&Value, bool),
    until: fn(&str) -> bool,
) -> Result<(), Refusal> {
    let summary = summary.get("task").unwrap_or(summary);
    if !fresh && until(text(summary, "/state")) {
        return Ok(());
    }
    let task = text(summary, "/task_id");
    let after = last_seq(summary);
    let (events, mut received) = mpsc::unbounded_channel();
    let following = served
        .backend
        .follow((served.route, (task, after)), &events);
    tokio::pin!(following);
    // An end is left to the follow, which returns once it confirmed it.
    let mut saw_end = false;
    let observe = |event: &Value, saw_end: &mut bool| {
        if text(event, "/kind") != "state" {
            return false;
        }
        let state = text(event, "/state");
        let seq = event.get("seq").and_then(Value::as_u64).unwrap_or(0);
        if seq > u64::from(after) && ended(state) {
            *saw_end = true;
            return false;
        }
        until(state) && !ended(state)
    };
    loop {
        tokio::select! {
            Some(event) = received.recv() => if observe(&event, &mut saw_end) {
                return Ok(());
            },
            followed = &mut following => {
                followed?;
                // The task ended: whatever is still queued is its last events.
                while let Ok(event) = received.try_recv() {
                    if observe(&event, &mut saw_end) {
                        return Ok(());
                    }
                }
                return if saw_end {
                    Ok(())
                } else {
                    Err(Refusal::named("internal"))
                };
            }
        }
    }
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "view_local_tests.rs"]
mod local_tests;

#[cfg(all(test, unix))]
#[path = "view_remote_tests.rs"]
mod remote_tests;

#[cfg(all(test, unix))]
#[path = "view_remote_stream_tests.rs"]
mod remote_stream_tests;
