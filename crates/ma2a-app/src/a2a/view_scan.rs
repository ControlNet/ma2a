//! Bounded raw-message scanning for local task events.

use std::collections::VecDeque;

use serde_json::{Value, json};

use super::{Served, last_seq, text};
use crate::a2a::{
    backend::{Refusal, fields},
    mapping,
};

/// Newest Agent prompt tracked separately from rendered history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::a2a) enum WaitingPrompt {
    Absent,
    Message(Value),
    Elided,
}

impl WaitingPrompt {
    pub(in crate::a2a) const fn as_ref(&self) -> mapping::Prompt<'_> {
        match self {
            Self::Absent => mapping::Prompt::Absent,
            Self::Message(message) => mapping::Prompt::Message(message),
            Self::Elided => mapping::Prompt::Elided,
        }
    }

    pub(in crate::a2a) fn take_message(&mut self) -> Option<Value> {
        match self {
            Self::Message(_) => match std::mem::replace(self, Self::Absent) {
                Self::Message(message) => Some(message),
                _ => None,
            },
            Self::Absent | Self::Elided => None,
        }
    }
}

/// Newest Agent prompt in raw local API form until the scan finishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RawPrompt {
    Absent,
    Message(String, Value),
    Elided,
}

/// Bounded raw-message tail and newest Agent prompt accumulated across local event pages.
pub(super) struct EventScan {
    history_limit: Option<usize>,
    pub(super) tail: VecDeque<(String, Value)>,
    pub(super) prompt: RawPrompt,
}

impl EventScan {
    pub(super) fn new(history_limit: Option<usize>, input: Option<&Value>) -> Self {
        let mut scan = Self {
            history_limit,
            tail: VecDeque::with_capacity(history_limit.map_or(0, |limit| limit.min(64))),
            prompt: RawPrompt::Absent,
        };
        if let Some(input) = input.filter(|input| !input.is_null()) {
            scan.push_history("input".to_owned(), input.clone());
        }
        scan
    }

    fn push_history(&mut self, id: String, message: Value) {
        if self.history_limit == Some(0) {
            return;
        }
        if let Some(limit) = self.history_limit
            && self.tail.len() == limit
        {
            self.tail.pop_front();
        }
        self.tail.push_back((id, message));
    }

    pub(super) fn finish(self, task: &str, need_prompt: bool) -> (Vec<Value>, WaitingPrompt) {
        let history: Vec<Value> = self
            .tail
            .into_iter()
            .map(|(id, message)| mapping::message(&message, (task, &id)))
            .collect();
        let prompt = match self.prompt {
            _ if !need_prompt => WaitingPrompt::Absent,
            RawPrompt::Absent => WaitingPrompt::Absent,
            RawPrompt::Elided => WaitingPrompt::Elided,
            RawPrompt::Message(id, message) => {
                let expected_id = format!("{task}-{id}");
                let mapped = history
                    .iter()
                    .rev()
                    .find(|entry| {
                        entry.get("messageId").and_then(Value::as_str) == Some(&expected_id)
                    })
                    .cloned()
                    .unwrap_or_else(|| mapping::message(&message, (task, &id)));
                WaitingPrompt::Message(mapped)
            }
        };
        (history, prompt)
    }
}

/// Reads retained message events of a local task up to `last_seq`, keeping only the requested
/// history tail raw until conversion and tracking the newest Agent prompt (or its elision)
/// separately.
pub(super) async fn local_events(
    served: Served<'_>,
    details: &Value,
    (history_limit, need_prompt): (Option<usize>, bool),
) -> Result<(Vec<Value>, WaitingPrompt), Refusal> {
    let task = text(details, "/task/task_id");
    let mut scan = EventScan::new(history_limit, details.get("input"));
    // Only the events the details counted, so the history agrees with the state beside it.
    let last = u64::from(last_seq(details));
    let mut after = Some(0);
    while let Some(from) = after.filter(|from| *from < last) {
        let fields = fields([("task_id", json!(task)), ("after", json!(from))]);
        let page = served.backend.local("agent_task_events", fields).await?;
        after = add_page(&mut scan, &page, (from, last));
    }
    Ok(scan.finish(task, need_prompt))
}

/// Scans one page of a task's events after `after`, up to `last`, retaining the bounded raw
/// history tail and updating `scan.prompt`; returns where the next page starts, while one is
/// left to read.
pub(super) fn add_page(
    scan: &mut EventScan,
    page: &Value,
    (after, last): (u64, u64),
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
            let id = format!("m{seq}");
            let role = event
                .get("message_role")
                .and_then(Value::as_str)
                .or_else(|| message.get("role").and_then(Value::as_str));
            if role == Some("agent") {
                scan.prompt = RawPrompt::Message(id.clone(), message.clone());
            }
            scan.push_history(id, message.clone());
        } else if event.get("kind").and_then(Value::as_str) == Some("message")
            && event.get("message_elided") == Some(&Value::Bool(true))
            && event.get("message_role").and_then(Value::as_str) == Some("agent")
        {
            // Only an elided Agent message clears an earlier question; an elided creator reply
            // leaves the waiting prompt intact.
            scan.prompt = RawPrompt::Elided;
        }
    }
    page.get("more")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        .then_some(after)
}
