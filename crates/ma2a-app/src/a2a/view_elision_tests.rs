//! Local elided creator-reply and live-stream promptElided tests.

use ma2a_core::service::{
    AgentEvent, AgentEventBody, AgentId, AgentMessage, AgentTaskDetails, AgentTaskId,
    AgentTaskState, MessagePart, MessageRole,
};
use ma2a_runtime::api::{agent_event_value, agent_task_details_value};
use serde_json::{Value, json};

use super::LocalStandIn;
use crate::{
    a2a::{
        backend::{Backend, Route},
        mapping::Detail,
        stream::{Lifecycle, Owned, respond},
        view::{Served, task},
    },
    test_daemon::{TestResult, summary},
};

#[tokio::test]
async fn an_elided_creator_reply_preserves_the_waiting_agent_question() -> TestResult {
    // Given: a waiting local task with a short Agent question followed by an elided creator
    // reply that the Agent has not acknowledged yet.
    let id = AgentTaskId::from_bytes([12; 16]);
    let mut item = summary(id, "lead")?;
    (item.state, item.last_seq, item.changed_ms) = (AgentTaskState::Waiting, 4, 2_000);
    let input = AgentMessage::new(MessageRole::User, vec![MessagePart::Text("start".into())])?;
    let details = agent_task_details_value(&AgentTaskDetails::new(item, input));
    let question = AgentMessage::new(
        MessageRole::Agent,
        vec![MessagePart::Text("Which option?".into())],
    )?;
    let elided_reply = AgentMessage::new(
        MessageRole::User,
        vec![MessagePart::Text("\t".repeat(12_000))],
    )?;
    let events = vec![
        agent_event_value(&AgentEvent::new(
            1,
            1_100,
            AgentEventBody::State(AgentTaskState::Running, None),
        )),
        agent_event_value(&AgentEvent::new(
            2,
            1_200,
            AgentEventBody::Message(question),
        )),
        agent_event_value(&AgentEvent::new(
            3,
            1_300,
            AgentEventBody::State(AgentTaskState::Waiting, None),
        )),
        agent_event_value(&AgentEvent::new(
            4,
            2_000,
            AgentEventBody::Message(elided_reply),
        )),
    ];
    let fourth = events.get(3).ok_or("missing fourth event")?;
    assert_eq!(fourth.get("message"), Some(&Value::Null));
    assert_eq!(fourth.get("message_role"), Some(&json!("user")));
    assert_eq!(fourth.get("message_elided"), Some(&json!(true)));
    let daemon = LocalStandIn::start(details, events)?;
    let backend = Backend {
        state_dir: daemon.state_dir.clone(),
        paths: daemon.paths.clone(),
    };
    let route = Route::Local(AgentId::new("lead")?);
    let served = Served {
        backend: &backend,
        route: &route,
        base: "http://127.0.0.1",
    };

    // When
    let full = task(
        served,
        &id.to_string(),
        Detail {
            history: None,
            artifacts: false,
        },
    )
    .await
    .map_err(|refusal| refusal.0)?;
    let zero = task(
        served,
        &id.to_string(),
        Detail {
            history: Some(0),
            artifacts: false,
        },
    )
    .await
    .map_err(|refusal| refusal.0)?;

    // Then: both views keep the Agent question and do not report promptElided.
    for shown in [&full, &zero] {
        assert_eq!(
            shown.pointer("/status/state"),
            Some(&json!("TASK_STATE_INPUT_REQUIRED"))
        );
        assert_eq!(
            shown.pointer("/status/message/parts/0/text"),
            Some(&json!("Which option?")),
            "elided creator reply hid the waiting Agent question: {shown}"
        );
        assert_eq!(
            shown.pointer("/metadata/ma2a/promptElided"),
            Some(&json!(false)),
            "elided creator reply must not set promptElided: {shown}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn live_stream_carries_prompt_elided_into_waiting_status_update() -> TestResult {
    // Given: a task that opens WORKING at seq 1, then emits an elided Agent question at seq 2
    // and transitions to INPUT_REQUIRED at seq 3.
    let id = AgentTaskId::from_bytes([13; 16]);
    let input = AgentMessage::new(MessageRole::User, vec![MessagePart::Text("start".into())])?;
    let mut running = summary(id, "lead")?;
    (running.state, running.last_seq, running.changed_ms) = (AgentTaskState::Running, 1, 1_000);
    let mut waiting = summary(id, "lead")?;
    (waiting.state, waiting.last_seq, waiting.changed_ms) = (AgentTaskState::Waiting, 3, 3_000);
    let elided_question = AgentMessage::new(
        MessageRole::Agent,
        vec![MessagePart::Text("\t".repeat(12_000))],
    )?;
    let events = vec![
        agent_event_value(&AgentEvent::new(
            1,
            1_000,
            AgentEventBody::State(AgentTaskState::Running, None),
        )),
        agent_event_value(&AgentEvent::new(
            2,
            2_000,
            AgentEventBody::Message(elided_question),
        )),
        agent_event_value(&AgentEvent::new(
            3,
            3_000,
            AgentEventBody::State(AgentTaskState::Waiting, None),
        )),
    ];
    let daemon = LocalStandIn::start_with(
        vec![
            agent_task_details_value(&AgentTaskDetails::new(running, input.clone())),
            agent_task_details_value(&AgentTaskDetails::new(waiting, input)),
        ],
        events,
    )?;
    let backend = Backend {
        state_dir: daemon.state_dir.clone(),
        paths: daemon.paths.clone(),
    };
    let route = Route::Local(AgentId::new("lead")?);

    // When
    let body = respond(
        Owned {
            backend,
            route,
            base: "http://127.0.0.1".to_owned(),
        },
        Lifecycle {
            id: json!(1),
            method: "SendStreamingMessage",
            task: id.to_string(),
            history: None,
            until_waiting: true,
            sent_at: None,
        },
    )
    .into_body();
    let bytes = axum::body::to_bytes(body, 1 << 20).await?;
    let frames: Vec<Value> = String::from_utf8(bytes.to_vec())?
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;

    // Then: opening frame is WORKING, final frame is INPUT_REQUIRED with promptElided=true.
    let first = frames.first().ok_or("missing opening frame")?;
    let last = frames.last().ok_or("missing final frame")?;
    assert_eq!(
        first.pointer("/result/task/status/state"),
        Some(&json!("TASK_STATE_WORKING"))
    );
    assert_eq!(
        last.pointer("/result/statusUpdate/status/state"),
        Some(&json!("TASK_STATE_INPUT_REQUIRED"))
    );
    assert_eq!(last.pointer("/result/statusUpdate/status/message"), None);
    assert_eq!(
        last.pointer("/result/statusUpdate/metadata/ma2a/promptElided"),
        Some(&json!(true)),
        "live waiting statusUpdate must carry promptElided=true: {last}"
    );
    Ok(())
}
