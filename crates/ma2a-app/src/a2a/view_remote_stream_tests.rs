//! Remote streaming task views: tracking an Agent prompt across the opening snapshot.

use std::time::Duration;

use ma2a_core::service::{
    AgentAccept, AgentEvent, AgentEventBody, AgentMessage, AgentReply, AgentTaskDetails,
    AgentTaskId, AgentTaskState, FrameKind, MessagePart, MessageRole,
};
use serde_json::{Value, json};

use super::{Served, task};
use crate::{
    a2a::{
        backend::Backend,
        mapping::Detail,
        stream::{Lifecycle, Owned, respond},
    },
    test_daemon::{Daemon, Script, TestResult, answering, summary},
};

const TASK: AgentTaskId = AgentTaskId::from_bytes([8; 16]);

fn event_frame(seq: u32, body: AgentEventBody) -> TestResult<(FrameKind, Vec<u8>)> {
    let mut data = vec![1];
    data.extend(AgentEvent::new(seq, 2_000, body).to_bytes()?);
    Ok((FrameKind::Data, data))
}

fn details_script(state: AgentTaskState, last_seq: u32) -> TestResult<Script> {
    let mut item = summary(TASK, "worker")?;
    (item.state, item.last_seq, item.changed_ms) = (state, last_seq, 2_000);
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

fn watch_from_start(question: &str, extra: Vec<(FrameKind, Vec<u8>)>) -> TestResult<Script> {
    let prompt = AgentMessage::new(
        MessageRole::Agent,
        vec![MessagePart::Text(question.to_owned())],
    )?;
    let mut script = vec![
        (
            FrameKind::Accept,
            AgentAccept::Watching(AgentTaskState::Running, 1).encode()?,
        ),
        event_frame(1, AgentEventBody::State(AgentTaskState::Queued, None))?,
        event_frame(2, AgentEventBody::State(AgentTaskState::Running, None))?,
        event_frame(3, AgentEventBody::Message(prompt))?,
        event_frame(4, AgentEventBody::State(AgentTaskState::Waiting, None))?,
    ];
    script.extend(extra);
    Ok(script)
}

fn parse_sse_frames(text: &str) -> TestResult<Vec<Value>> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| Ok(serde_json::from_str(data)?))
        .collect()
}

async fn stream_frames(
    label: &str,
    scripts: Vec<Script>,
    lifecycle: Lifecycle,
) -> TestResult<Vec<Value>> {
    let daemon = Daemon::paging(label, scripts)?;
    let (backend, route) = Backend::standing_in(&daemon)?;
    let owned = Owned {
        backend,
        route,
        base: "http://127.0.0.1".to_owned(),
    };
    let body = respond(owned, lifecycle).into_body();
    let bytes = tokio::time::timeout(Duration::from_secs(30), axum::body::to_bytes(body, 1 << 20))
        .await??;
    parse_sse_frames(&String::from_utf8(bytes.to_vec())?)
}

#[tokio::test]
async fn opening_running_remote_snapshot_after_agent_message_delivers_question_on_wait()
-> TestResult {
    // Given: a remote task whose opening Running snapshot at seq 3 already includes an Agent
    // message at seq 3, followed by a standalone Waiting state event at seq 4.
    let get_waiting = details_script(AgentTaskState::Waiting, 4)?;
    let watch_waiting = watch_from_start("Which file?", Vec::new())?;
    let snapshot_daemon = Daemon::paging("remote-wait-get", vec![get_waiting, watch_waiting])?;
    let (snapshot_backend, snapshot_route) = Backend::standing_in(&snapshot_daemon)?;
    let snapshot = task(
        Served {
            backend: &snapshot_backend,
            route: &snapshot_route,
            base: "http://127.0.0.1",
        },
        &TASK.to_string(),
        Detail {
            history: None,
            artifacts: true,
        },
    )
    .await
    .map_err(|refusal| refusal.0)?;

    for history in [None, Some(0)] {
        // When: opening SendStreamingMessage at seq 3 and waiting for INPUT_REQUIRED.
        let frames = stream_frames(
            "remote-running-wait",
            vec![
                details_script(AgentTaskState::Running, 3)?,
                watch_from_start("Which file?", Vec::new())?,
            ],
            Lifecycle {
                id: json!(1),
                method: "SendStreamingMessage",
                task: TASK.to_string(),
                history,
                until_waiting: true,
                sent_at: None,
            },
        )
        .await?;

        // Then: the stream's Waiting update delivers the question matching GetTask.
        let first = frames.first().ok_or("missing opening frame")?;
        let last = frames.last().ok_or("missing final frame")?;
        assert_eq!(
            first.pointer("/result/task/status/state"),
            Some(&json!("TASK_STATE_WORKING"))
        );
        let expected_history = usize::from(history.is_none());
        assert_eq!(
            first
                .pointer("/result/task/history")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(expected_history)
        );
        assert_eq!(
            last.pointer("/result/statusUpdate/status/state"),
            Some(&json!("TASK_STATE_INPUT_REQUIRED")),
            "history={history:?}: stream failed to deliver INPUT_REQUIRED: {frames:?}"
        );
        assert_eq!(
            last.pointer("/result/statusUpdate/status/message/parts/0/text"),
            Some(&json!("Which file?")),
            "history={history:?}: remote stream closed on INPUT_REQUIRED without question: {last}"
        );
        assert_eq!(
            last.pointer("/result/statusUpdate/status/message/messageId"),
            Some(&json!(format!("{TASK}-m3")))
        );
        assert_eq!(
            last.pointer("/result/statusUpdate/status/message"),
            snapshot.pointer("/status/message")
        );
    }
    Ok(())
}

#[tokio::test]
async fn subscribing_at_running_remote_snapshot_delivers_question_on_wait() -> TestResult {
    // Given: a remote task running at seq 3 after an Agent question at seq 3, followed by
    // Waiting at seq 4 and Completed at seq 5.
    let mut completed = summary(TASK, "worker")?;
    (completed.state, completed.last_seq) = (AgentTaskState::Completed, 5);
    let subscribe_watch = watch_from_start(
        "Which file?",
        vec![
            event_frame(5, AgentEventBody::State(AgentTaskState::Completed, None))?,
            (
                FrameKind::Outcome,
                AgentReply::encode_outcome(&Ok(AgentReply::Summary(completed)))?,
            ),
        ],
    )?;

    // When: subscribing at seq 3.
    let sub_frames = stream_frames(
        "remote-running-sub",
        vec![details_script(AgentTaskState::Running, 3)?, subscribe_watch],
        Lifecycle {
            id: json!(1),
            method: "SubscribeToTask",
            task: TASK.to_string(),
            history: None,
            until_waiting: false,
            sent_at: None,
        },
    )
    .await?;

    // Then: the INPUT_REQUIRED frame carries the question with messageId `{TASK}-m3`.
    let waiting_frame = sub_frames
        .iter()
        .find(|frame| {
            frame.pointer("/result/statusUpdate/status/state")
                == Some(&json!("TASK_STATE_INPUT_REQUIRED"))
        })
        .ok_or("missing INPUT_REQUIRED frame in SubscribeToTask")?;
    assert_eq!(
        waiting_frame.pointer("/result/statusUpdate/status/message/parts/0/text"),
        Some(&json!("Which file?"))
    );
    assert_eq!(
        waiting_frame.pointer("/result/statusUpdate/status/message/messageId"),
        Some(&json!(format!("{TASK}-m3")))
    );
    Ok(())
}
