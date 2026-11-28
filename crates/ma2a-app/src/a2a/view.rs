//! Whole A2A tasks: the task's details, its history, and waiting for it to settle.

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{
    backend::{Backend, Refusal, Route, ended, fields},
    mapping::{self, Detail},
};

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

/// Newest Agent prompt tracked separately from rendered history.
#[derive(Clone, Debug, PartialEq, Eq)]
enum WaitingPrompt {
    Absent,
    Message(Value),
    Elided,
}

impl WaitingPrompt {
    const fn as_ref(&self) -> mapping::Prompt<'_> {
        match self {
            Self::Absent => mapping::Prompt::Absent,
            Self::Message(message) => mapping::Prompt::Message(message),
            Self::Elided => mapping::Prompt::Elided,
        }
    }
}

/// Reads retained message events of a local task up to `last_seq`, collecting history when
/// requested and tracking the newest Agent prompt (or its elision) separately.
async fn local_events(
    served: Served<'_>,
    details: &Value,
    collect_history: bool,
) -> Result<(Vec<Value>, WaitingPrompt), Refusal> {
    let task = text(details, "/task/task_id");
    let mut history = if collect_history {
        details
            .get("input")
            .filter(|input| !input.is_null())
            .map(|input| mapping::message(input, (task, "input")))
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };
    let mut prompt = WaitingPrompt::Absent;
    // Only the events the details counted, so the history agrees with the state beside it.
    let last = u64::from(last_seq(details));
    let mut after = Some(0);
    while let Some(from) = after.filter(|from| *from < last) {
        let fields = fields([("task_id", json!(task)), ("after", json!(from))]);
        let page = served.backend.local("agent_task_events", fields).await?;
        let collect = collect_history.then_some(&mut history);
        after = add_page((collect, &mut prompt), &page, (task, from, last));
    }
    Ok((history, prompt))
}

/// Adds the messages of one page of a task's events after `after`, up to the event `last`, to
/// `history` (when collected) and updates `prompt`; returns where the next page starts, while
/// one is left to read.
fn add_page(
    (mut history, prompt): (Option<&mut Vec<Value>>, &mut WaitingPrompt),
    page: &Value,
    (task, after, last): (&str, u64, u64),
) -> Option<u64> {
    let mut after = after;
    for event in page
        .get("events")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let seq = event.get("seq").and_then(Value::as_u64).unwrap_or(after);
        if seq > last {
            return None;
        }
        after = seq;
        if let Some(message) = event.get("message").filter(|message| !message.is_null()) {
            let mapped = mapping::message(message, (task, &format!("m{seq}")));
            if mapped.get("role").and_then(Value::as_str) == Some("ROLE_AGENT") {
                *prompt = WaitingPrompt::Message(mapped.clone());
            }
            if let Some(history) = history.as_deref_mut() {
                history.push(mapped);
            }
        } else if event.get("kind").and_then(Value::as_str) == Some("message")
            && event.get("message_elided") == Some(&Value::Bool(true))
        {
            // The local API omits role when eliding an oversized message; clear any earlier
            // Agent prompt so an older question cannot stand in for a newer elided one.
            *prompt = WaitingPrompt::Elided;
        }
    }
    page.get("more")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        .then_some(after)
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
    let waiting = text(details, "/task/state") == "waiting";
    // A waiting task's status shows its newest Agent message, read from its events even when
    // the caller asked for no history.
    let (history, prompt) = match served.route {
        Route::Local(_) => {
            let collect_history = detail.history != Some(0);
            if !collect_history && !waiting {
                (Vec::new(), WaitingPrompt::Absent)
            } else {
                local_events(served, details, collect_history).await?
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
            (history, prompt)
        }
    };
    Ok(mapping::task(
        details,
        (&history, prompt.as_ref(), served.base),
        detail,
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
