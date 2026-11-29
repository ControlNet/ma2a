//! The stream's follow decisions and its client-disconnect handling.

use std::{convert::Infallible, time::Duration};

use axum::response::sse::Event;
use serde_json::json;
use tokio::sync::mpsc;

use super::{Next, Position, next, while_connected};
use crate::a2a::{
    backend::ended,
    view::{WaitingPrompt, settled},
};

#[test]
fn a_continued_stream_closes_on_a_terminal_first_frame() {
    // Given: a message sent at event 2 to a task that completed before the first frame.
    let position = Position::new(
        ("completed".to_owned(), 1_000),
        settled,
        (5, WaitingPrompt::Absent),
    );

    // Then: nothing can follow the end.
    assert!(position.closes_at_once(Some(2)));
    let waiting = Position::new(
        ("waiting".to_owned(), 1_000),
        settled,
        (5, WaitingPrompt::Absent),
    );
    assert!(!waiting.closes_at_once(Some(2)));
    assert!(waiting.closes_at_once(None));
}

#[test]
fn events_the_first_frame_showed_are_not_sent_again() {
    // Given: a message sent at event 2; by the first frame, at event 4, the task took it
    // and waits again.
    let mut position = Position::new(
        ("waiting".to_owned(), 1_000),
        settled,
        (4, WaitingPrompt::Absent),
    );
    let state = |seq: u64, state: &str| json!({"seq": seq, "kind": "state", "state": state});

    // When: the follow replays from the message.
    let running = position.forward(&state(3, "running"), ("t", "b"));
    let waiting = position.forward(&state(4, "waiting"), ("t", "b"));

    // Then: neither is sent, and the stream closes on the wait the frame showed.
    assert_eq!(running, (None, false));
    assert_eq!(waiting, (None, true));
    let mut subscribed = Position::new(
        ("running".to_owned(), 1_000),
        ended,
        (4, WaitingPrompt::Absent),
    );
    let live = subscribed.forward(&state(5, "completed"), ("t", "b"));
    assert!(live.0.is_some() && live.1);
}

#[test]
fn a_wait_the_first_frame_no_longer_showed_does_not_close_the_stream() {
    // Given: a message sent at event 5; by the first frame, at event 10, the task waited at
    // event 8, took another message, and runs again.
    let mut position = Position::new(
        ("running".to_owned(), 1_000),
        settled,
        (10, WaitingPrompt::Absent),
    );
    let state = |seq: u64, state: &str| json!({"seq": seq, "kind": "state", "state": state});

    // When: the follow replays from the message.
    let superseded = position.forward(&state(8, "waiting"), ("t", "b"));
    let running = position.forward(&state(10, "running"), ("t", "b"));
    let waiting = position.forward(&state(11, "waiting"), ("t", "b"));

    // Then: only the wait after the frame closes the stream.
    assert_eq!(superseded, (None, false));
    assert_eq!(running, (None, false));
    assert!(waiting.0.is_some() && waiting.1);
}

#[test]
fn progress_and_agent_messages_keep_the_last_state_timestamp_across_replay() {
    // Given: a task whose last state change before `shown` was at 1_500 ms.
    let mut position = Position::new(
        ("running".to_owned(), 1_500),
        ended,
        (4, WaitingPrompt::Absent),
    );
    let stamp = |update: Option<serde_json::Value>| {
        update
            .and_then(|value| value.pointer("/statusUpdate/status/timestamp").cloned())
            .and_then(|value| value.as_str().map(str::to_owned))
    };

    // Replayed progress before `shown` leaves the snapshot's state timestamp intact.
    let replayed = position.forward(
        &json!({"seq": 4, "at_ms": 1_800, "kind": "progress", "text": "old"}),
        ("t", "b"),
    );
    assert_eq!(replayed, (None, false));

    // Live progress and an Agent message after `shown` keep 1_500 ms; a real transition moves it.
    let progress = position.forward(
        &json!({"seq": 5, "at_ms": 2_000, "kind": "progress", "text": "half"}),
        ("t", "b"),
    );
    let message = position.forward(
        &json!({
            "seq": 6, "at_ms": 2_500, "kind": "message",
            "message": {"role": "agent", "parts": [{"kind": "text", "content": "hi"}]},
        }),
        ("t", "b"),
    );
    let waiting = position.forward(
        &json!({"seq": 7, "at_ms": 3_000, "kind": "state", "state": "waiting"}),
        ("t", "b"),
    );
    let at = crate::a2a::time::format;
    assert_eq!(stamp(progress.0), Some(at(1_500)));
    assert_eq!(stamp(message.0), Some(at(1_500)));
    assert_eq!(stamp(waiting.0), Some(at(3_000)));
}

#[tokio::test]
async fn a_disconnected_client_ends_the_follow_of_a_quiet_task() {
    // Given: a follow that never ends and no event to forward.
    let (frames, client) = mpsc::channel::<Result<Event, Infallible>>(1);
    let (_events, mut received) = mpsc::unbounded_channel();
    let following = std::pin::pin!(std::future::pending());

    // When
    drop(client);
    let next = tokio::time::timeout(
        Duration::from_secs(5),
        next(&mut received, following, &frames),
    )
    .await;

    // Then
    assert!(matches!(next, Ok(Next::Gone)));
}

#[tokio::test(start_paused = true)]
async fn a_disconnected_client_ends_a_stream_still_reading_its_task() {
    // Given: a first read of the task that never answers.
    let (frames, client) = mpsc::channel::<Result<Event, Infallible>>(1);

    // When
    drop(client);
    let ended = tokio::time::timeout(
        Duration::from_secs(5),
        while_connected(&frames, std::future::pending::<()>()),
    )
    .await;

    // Then
    assert!(ended.is_ok());
}

#[test]
fn elided_agent_message_sets_prompt_elided_for_waiting_and_resets_on_new_agent_message() {
    let mut position = Position::new(
        ("running".to_owned(), 1_000),
        settled,
        (1, WaitingPrompt::Absent),
    );
    let elided_agent = json!({
        "seq": 2, "kind": "message", "message": null, "message_role": "agent", "message_elided": true,
    });
    let elided_user = json!({
        "seq": 3, "kind": "message", "message": null, "message_role": "user", "message_elided": true,
    });
    assert_eq!(position.forward(&elided_agent, ("t", "b")), (None, false));
    assert_eq!(position.forward(&elided_user, ("t", "b")), (None, false));

    let waiting = json!({"seq": 4, "at_ms": 2_000, "kind": "state", "state": "waiting"});
    let (update, closes) = position.forward(&waiting, ("t", "b"));
    assert!(closes);
    assert_eq!(
        update
            .as_ref()
            .and_then(|v| v.pointer("/statusUpdate/metadata/ma2a/promptElided")),
        Some(&json!(true))
    );

    // Moving back to running and waiting without a new Agent message keeps promptElided.
    let running = json!({"seq": 5, "at_ms": 2_500, "kind": "state", "state": "running"});
    let waiting_without_message =
        json!({"seq": 6, "at_ms": 2_600, "kind": "state", "state": "waiting"});
    assert!(!position.forward(&running, ("t", "b")).1);
    let (still_elided, closes) = position.forward(&waiting_without_message, ("t", "b"));
    assert!(closes);
    assert_eq!(
        still_elided
            .as_ref()
            .and_then(|v| v.pointer("/statusUpdate/metadata/ma2a/promptElided")),
        Some(&json!(true))
    );

    // A newer non-elided Agent message clears promptElided.
    let short_agent = json!({
        "seq": 7, "kind": "message", "message_role": "agent", "message_elided": false,
        "message": {"role": "agent", "parts": [{"kind": "text", "content": "ok?"}]},
    });
    let waiting_again = json!({"seq": 8, "at_ms": 3_000, "kind": "state", "state": "waiting"});
    assert!(position.forward(&short_agent, ("t", "b")).0.is_some());
    let (second_wait, closes) = position.forward(&waiting_again, ("t", "b"));
    assert!(closes);
    assert_eq!(
        second_wait
            .as_ref()
            .and_then(|v| v.pointer("/statusUpdate/metadata")),
        None
    );

    // Starting from an already-elided opening snapshot carries promptElided into waiting.
    let mut from_elided = Position::new(
        ("running".to_owned(), 1_000),
        settled,
        (2, WaitingPrompt::Elided),
    );
    let (live_wait, closes) = from_elided.forward(&waiting, ("t", "b"));
    assert!(closes);
    assert_eq!(
        live_wait
            .as_ref()
            .and_then(|v| v.pointer("/statusUpdate/metadata/ma2a/promptElided")),
        Some(&json!(true))
    );

    // Starting with an undelivered prompt delivers it once on waiting and clears it afterwards.
    let pending = json!({"messageId": "t-m2", "role": "ROLE_AGENT", "parts": [{"text": "Which?"}]});
    let mut from_pending = Position::new(
        ("running".to_owned(), 1_000),
        ended,
        (2, WaitingPrompt::Message(pending.clone())),
    );
    let (delivered, closes) = from_pending.forward(&waiting, ("t", "b"));
    assert!(!closes);
    assert_eq!(
        delivered
            .as_ref()
            .and_then(|v| v.pointer("/statusUpdate/status/message")),
        Some(&pending)
    );
    assert!(!from_pending.forward(&running, ("t", "b")).1);
    let (re_waited, closes) = from_pending.forward(&waiting_without_message, ("t", "b"));
    assert!(!closes);
    assert_eq!(
        re_waited
            .as_ref()
            .and_then(|v| v.pointer("/statusUpdate/status/message")),
        None
    );
}

#[test]
fn replay_prompt_tracking_delivers_replayed_agent_question_on_waiting() {
    let replayed_question = json!({
        "seq": 3, "kind": "message", "message_role": "agent", "message_elided": false,
        "message": {"role": "agent", "parts": [{"kind": "text", "content": "Which file?"}]},
    });
    let waiting = json!({"seq": 4, "at_ms": 3_000, "kind": "state", "state": "waiting"});

    let mut without_tracking = Position::new(
        ("running".to_owned(), 1_000),
        settled,
        (3, WaitingPrompt::Absent),
    );
    assert_eq!(
        without_tracking.forward(&replayed_question, ("t", "b")),
        (None, false)
    );
    let (plain_wait, _) = without_tracking.forward(&waiting, ("t", "b"));
    assert_eq!(
        plain_wait
            .as_ref()
            .and_then(|v| v.pointer("/statusUpdate/status/message")),
        None
    );

    let mut with_tracking = Position::new(
        ("running".to_owned(), 1_000),
        settled,
        (3, WaitingPrompt::Absent),
    );
    with_tracking.track_replay_prompt();
    assert_eq!(
        with_tracking.forward(&replayed_question, ("t", "b")),
        (None, false)
    );
    let (delivered, closes) = with_tracking.forward(&waiting, ("t", "b"));
    assert!(closes);
    assert_eq!(
        delivered
            .as_ref()
            .and_then(|v| v.pointer("/statusUpdate/status/message/messageId")),
        Some(&json!("t-m3"))
    );
    assert_eq!(
        delivered
            .as_ref()
            .and_then(|v| v.pointer("/statusUpdate/status/message/parts/0/text")),
        Some(&json!("Which file?"))
    );
}
