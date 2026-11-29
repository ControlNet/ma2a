//! Turning followed Agent v1 events into A2A `statusUpdate` and `artifactUpdate` frames,
//! tracking the task's current state and last state-change timestamp.

use serde_json::{Value, json};

use super::super::{backend::ended, mapping, time, view::WaitingPrompt};

pub(super) fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn message_role(event: &Value) -> &str {
    let direct = text(event, "/message_role");
    if direct.is_empty() {
        text(event, "/message/role")
    } else {
        direct
    }
}

/// The status or artifact update one local API event becomes, if any.
fn update(
    event: &Value,
    (task, current, changed_ms, base): (&str, &str, u64, &str),
    prompt: &mut WaitingPrompt,
) -> Option<Value> {
    let status = |message: Option<Value>, elided: bool| {
        let mut status = json!({
            "state": mapping::state(current),
            "timestamp": time::format(changed_ms),
        });
        if let (Some(message), Some(object)) = (message, status.as_object_mut()) {
            object.insert("message".to_owned(), message);
        }
        let mut update = json!({"taskId": task, "contextId": task, "status": status});
        if elided && let Some(object) = update.as_object_mut() {
            object.insert(
                "metadata".to_owned(),
                json!({"ma2a": {"promptElided": true}}),
            );
        }
        json!({"statusUpdate": update})
    };
    let seq = event.get("seq").and_then(Value::as_u64).unwrap_or_default();
    match text(event, "/kind") {
        "state" => {
            let (message, elided) = if current == "waiting" {
                (
                    prompt.take_message(),
                    matches!(prompt, WaitingPrompt::Elided),
                )
            } else {
                (None, false)
            };
            Some(status(message, elided))
        }
        // The creator's own messages are already in the task's history.
        "message" if message_role(event) == "agent" => {
            if event.get("message_elided") == Some(&Value::Bool(true)) {
                (current == "waiting").then(|| status(None, true))
            } else {
                let message = event.get("message").unwrap_or(&Value::Null);
                Some(status(
                    Some(mapping::message(message, (task, &format!("m{seq}")))),
                    false,
                ))
            }
        }
        "progress" => {
            let progress = text(event, "/text");
            Some(status(
                Some(mapping::agent_text(task, (&format!("p{seq}"), progress))),
                false,
            ))
        }
        "artifact" => {
            let artifact =
                mapping::artifact(event.get("artifact").unwrap_or(&Value::Null), (base, task));
            Some(json!({"artifactUpdate": {
                "taskId": task,
                "contextId": task,
                "artifact": artifact,
                "append": false,
                "lastChunk": true,
            }}))
        }
        _ => None,
    }
}

/// Where a followed stream stands.
pub(super) struct Position {
    /// The state the stream last showed.
    pub(super) current: String,
    /// When the task's state last changed, in Unix milliseconds.
    changed_ms: u64,
    /// The states the stream closes on.
    finishes: fn(&str) -> bool,
    /// The newest event the first frame already showed.
    shown: u64,
    /// Whether the first frame showed a state the stream closes on.
    shown_finished: bool,
    /// Pending Agent prompt or elision carried from the opening snapshot or earlier events.
    prompt: WaitingPrompt,
    /// Whether replayed Agent messages (`seq <= shown`) update `prompt`.
    replay_prompt: bool,
}

impl Position {
    /// Where a stream stands once its first frame showed `current` as of event `shown`.
    pub(super) fn new(
        (current, changed_ms): (String, u64),
        finishes: fn(&str) -> bool,
        (shown, prompt): (u64, WaitingPrompt),
    ) -> Self {
        Self {
            shown_finished: finishes(&current),
            current,
            changed_ms,
            finishes,
            shown,
            prompt,
            replay_prompt: false,
        }
    }

    /// Tracks the newest Agent message replayed up to `shown` so entering `waiting` delivers it
    /// when the opening frame did not.
    pub(super) const fn track_replay_prompt(&mut self) {
        self.replay_prompt = true;
    }

    /// Whether the stream closes with its first frame. An ended task never changes again;
    /// after a message to a waiting task, only a state reached since then counts.
    pub(super) fn closes_at_once(&self, sent_at: Option<u32>) -> bool {
        ended(&self.current) || (sent_at.is_none() && (self.finishes)(&self.current))
    }

    /// The update one followed event becomes, and whether the stream closes with it. An
    /// event the first frame already showed still moves the state, but is not sent again,
    /// and closes the stream only when the frame showed a state it closes on: a wait the task
    /// left again before the frame must not end a stream whose frame shows it working.
    pub(super) fn forward(
        &mut self,
        event: &Value,
        (task, base): (&str, &str),
    ) -> (Option<Value>, bool) {
        let kind = text(event, "/kind");
        let state = kind == "state";
        let seq = event.get("seq").and_then(Value::as_u64).unwrap_or_default();
        if state {
            text(event, "/state").clone_into(&mut self.current);
            self.changed_ms = event
                .get("at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(self.changed_ms);
        } else if kind == "message"
            && message_role(event) == "agent"
            && (seq > self.shown || self.replay_prompt)
        {
            self.prompt = if event.get("message_elided") == Some(&Value::Bool(true)) {
                WaitingPrompt::Elided
            } else if seq <= self.shown
                && let Some(message) = event.get("message").filter(|message| !message.is_null())
            {
                WaitingPrompt::Message(mapping::message(message, (task, &format!("m{seq}"))))
            } else {
                WaitingPrompt::Absent
            };
        }
        let update = if seq > self.shown {
            update(
                event,
                (task, &self.current, self.changed_ms, base),
                &mut self.prompt,
            )
        } else {
            None
        };
        let closes = (self.finishes)(&self.current) && (seq > self.shown || self.shown_finished);
        (update, state && closes)
    }
}
