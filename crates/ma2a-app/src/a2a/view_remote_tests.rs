//! Remote waiting-task views: projecting the Agent's prompt up to the snapshot cursor.

use std::time::Duration;

use ma2a_core::service::{
    AgentAccept, AgentEvent, AgentEventBody, AgentMessage, AgentReply, AgentTaskDetails,
    AgentTaskId, AgentTaskState, FrameKind, MessagePart, MessageRole, ServiceError,
};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::{Served, task};
use crate::{
    a2a::{
        backend::{Backend, Refusal},
        mapping::Detail,
        remote::CALL_DEADLINE,
        stream::{Lifecycle, Owned, respond},
    },
    test_daemon::{Daemon, Script, TestResult, answering, summary},
};

const TASK: AgentTaskId = AgentTaskId::from_bytes([7; 16]);

fn event_frame(seq: u32, body: AgentEventBody) -> TestResult<(FrameKind, Vec<u8>)> {
    let mut data = vec![1];
    data.extend(AgentEvent::new(seq, 2_000, body).to_bytes()?);
    Ok((FrameKind::Data, data))
}

fn waiting_details(last_seq: u32) -> TestResult<Script> {
    let mut item = summary(TASK, "worker")?;
    (item.state, item.last_seq, item.changed_ms) = (AgentTaskState::Waiting, last_seq, 2_000);
    let input = AgentMessage::new(
        MessageRole::User,
        vec![MessagePart::Text("ask Which file?".into())],
    )?;
    let details = AgentTaskDetails::new(item, input);
    answering(
        AgentAccept::Admitted,
        &AgentReply::Details(Box::new(details)),
    )
}

fn question_watch(question: &str) -> TestResult<Script> {
    let prompt = AgentMessage::new(
        MessageRole::Agent,
        vec![MessagePart::Text(question.to_owned())],
    )?;
    Ok(vec![
        (
            FrameKind::Accept,
            AgentAccept::Watching(AgentTaskState::Waiting, 1).encode()?,
        ),
        event_frame(1, AgentEventBody::State(AgentTaskState::Queued, None))?,
        event_frame(2, AgentEventBody::State(AgentTaskState::Running, None))?,
        event_frame(3, AgentEventBody::Message(prompt))?,
        event_frame(4, AgentEventBody::State(AgentTaskState::Waiting, None))?,
    ])
}

#[tokio::test]
async fn a_remote_waiting_task_shows_the_agents_question_without_history() -> TestResult {
    let scripts = vec![waiting_details(4)?, question_watch("Which file?")?];
    let daemon = Daemon::paging("waiting-get-zero", scripts)?;
    let (backend, route) = Backend::standing_in(&daemon)?;
    let served = Served {
        backend: &backend,
        route: &route,
        base: "http://127.0.0.1",
    };
    let no_history = Detail {
        history: Some(0),
        artifacts: true,
    };

    let shown = task(served, &TASK.to_string(), no_history)
        .await
        .map_err(|refusal| refusal.0)?;

    assert_eq!(
        shown.pointer("/status/state"),
        Some(&json!("TASK_STATE_INPUT_REQUIRED"))
    );
    assert_eq!(
        shown.pointer("/status/message/role"),
        Some(&json!("ROLE_AGENT"))
    );
    assert_eq!(
        shown.pointer("/status/message/parts/0/text"),
        Some(&json!("Which file?"))
    );
    assert_eq!(
        shown.pointer("/status/message/messageId"),
        Some(&json!(format!("{TASK}-m3")))
    );
    assert_eq!(shown.get("history"), Some(&json!([])));
    Ok(())
}

#[tokio::test]
async fn a_remote_waiting_task_keeps_remote_history_and_full_escaped_prompt() -> TestResult {
    let question = "\t".repeat(11_000);
    let scripts = vec![waiting_details(4)?, question_watch(&question)?];
    let daemon = Daemon::paging("waiting-get-full", scripts)?;
    let (backend, route) = Backend::standing_in(&daemon)?;
    let served = Served {
        backend: &backend,
        route: &route,
        base: "http://127.0.0.1",
    };
    let full = Detail {
        history: None,
        artifacts: true,
    };

    let shown = task(served, &TASK.to_string(), full)
        .await
        .map_err(|refusal| refusal.0)?;

    assert_eq!(
        shown.pointer("/status/message/parts/0/text"),
        Some(&json!(question))
    );
    assert_eq!(
        shown.get("history").and_then(Value::as_array).map(Vec::len),
        Some(1)
    );
    Ok(())
}

#[tokio::test]
async fn subscribe_opening_frame_shows_remote_waiting_question() -> TestResult {
    let mut ended = summary(TASK, "worker")?;
    (ended.state, ended.last_seq) = (AgentTaskState::Completed, 5);
    let follow_end = vec![
        (
            FrameKind::Accept,
            AgentAccept::Watching(AgentTaskState::Waiting, 5).encode()?,
        ),
        event_frame(5, AgentEventBody::State(AgentTaskState::Completed, None))?,
        (
            FrameKind::Outcome,
            AgentReply::encode_outcome(&Ok(AgentReply::Summary(ended)))?,
        ),
    ];
    let scripts = vec![
        waiting_details(4)?,
        question_watch("Which file?")?,
        follow_end,
    ];
    let daemon = Daemon::paging("waiting-sse", scripts)?;
    let (backend, route) = Backend::standing_in(&daemon)?;
    let owned = Owned {
        backend,
        route,
        base: "http://127.0.0.1".to_owned(),
    };
    let lifecycle = Lifecycle {
        id: json!(1),
        method: "SubscribeToTask",
        task: TASK.to_string(),
        history: None,
        until_waiting: false,
        sent_at: None,
    };

    let body = respond(owned, lifecycle).into_body();
    let bytes = tokio::time::timeout(Duration::from_secs(30), axum::body::to_bytes(body, 1 << 20))
        .await??;
    let text = String::from_utf8(bytes.to_vec())?;
    let first = text
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .ok_or("no opening SSE frame")?;
    let frame: Value = serde_json::from_str(first)?;

    assert_eq!(
        frame.pointer("/result/task/status/state"),
        Some(&json!("TASK_STATE_INPUT_REQUIRED"))
    );
    assert_eq!(
        frame.pointer("/result/task/status/message/parts/0/text"),
        Some(&json!("Which file?"))
    );
    assert!(text.contains("TASK_STATE_COMPLETED"), "{text}");
    Ok(())
}

#[tokio::test]
async fn a_pruned_snapshot_cursor_stops_without_taking_later_messages() -> TestResult {
    let old = AgentMessage::new(MessageRole::Agent, vec![MessagePart::Text("old?".into())])?;
    let later = AgentMessage::new(MessageRole::Agent, vec![MessagePart::Text("later".into())])?;
    let watch = vec![
        (
            FrameKind::Accept,
            AgentAccept::Watching(AgentTaskState::Waiting, 1).encode()?,
        ),
        event_frame(1, AgentEventBody::State(AgentTaskState::Queued, None))?,
        event_frame(2, AgentEventBody::State(AgentTaskState::Running, None))?,
        event_frame(3, AgentEventBody::Message(old))?,
        event_frame(5, AgentEventBody::Message(later))?,
    ];
    let scripts = vec![waiting_details(4)?, watch];
    let daemon = Daemon::paging("waiting-pruned", scripts)?;
    let (backend, route) = Backend::standing_in(&daemon)?;
    let served = Served {
        backend: &backend,
        route: &route,
        base: "http://127.0.0.1",
    };
    let no_history = Detail {
        history: Some(0),
        artifacts: false,
    };

    let shown = task(served, &TASK.to_string(), no_history)
        .await
        .map_err(|refusal| refusal.0)?;

    assert_eq!(
        shown.pointer("/status/message/parts/0/text"),
        Some(&json!("old?"))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_stalled_or_excessive_remote_waiting_prompt_read_is_bounded() -> TestResult {
    let scripts = vec![waiting_details(4)?, Vec::new()];
    let daemon = Daemon::paging("waiting-stall", scripts)?;
    let (backend, route) = Backend::standing_in(&daemon)?;
    let served = Served {
        backend: &backend,
        route: &route,
        base: "http://127.0.0.1",
    };
    let started = Instant::now();
    let no_history = Detail {
        history: Some(0),
        artifacts: false,
    };

    let got = tokio::time::timeout(
        CALL_DEADLINE * 2,
        task(served, &TASK.to_string(), no_history),
    )
    .await;

    assert_eq!(
        got.ok(),
        Some(Err(Refusal::named(ServiceError::TimedOut.name())))
    );
    assert_eq!(started.elapsed(), CALL_DEADLINE);

    // A target sending more events than a valid task can retain is refused as internal.
    let mut flood = vec![(
        FrameKind::Accept,
        AgentAccept::Watching(AgentTaskState::Waiting, 1).encode()?,
    )];
    for seq in 1..=322 {
        flood.push(event_frame(seq, AgentEventBody::progress("p")?)?);
    }
    let daemon = Daemon::paging("waiting-flood", vec![waiting_details(500)?, flood])?;
    let (backend, route) = Backend::standing_in(&daemon)?;
    let served = Served {
        backend: &backend,
        route: &route,
        base: "http://127.0.0.1",
    };
    assert_eq!(
        task(served, &TASK.to_string(), no_history).await,
        Err(Refusal::named("internal"))
    );
    Ok(())
}
