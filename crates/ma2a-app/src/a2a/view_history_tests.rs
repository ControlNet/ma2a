//! Bounded `historyLength: 1` conversion checks against a multi-page local stand-in.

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
        view::{Served, task},
    },
    test_daemon::{TestResult, summary},
};

#[tokio::test]
async fn history_length_one_converts_only_the_tail_and_tracks_waiting_prompt() -> TestResult {
    // Given: a multi-page local task (>128 events) with large structured early messages,
    // a short Agent question, and a short final creator reply before waiting.
    let id = AgentTaskId::from_bytes([11; 16]);
    let mut item = summary(id, "lead")?;
    (item.state, item.last_seq, item.changed_ms) = (AgentTaskState::Waiting, 132, 5_000);
    let large_json = json!(vec![1_u32; 400]).to_string();
    let input = AgentMessage::new(
        MessageRole::User,
        vec![MessagePart::Data(large_json.clone())],
    )?;
    let details = agent_task_details_value(&AgentTaskDetails::new(item, input));
    let mut events = vec![agent_event_value(&AgentEvent::new(
        1,
        1_000,
        AgentEventBody::State(AgentTaskState::Running, None),
    ))];
    for seq in 2_u32..=129 {
        let role = if seq % 2 == 0 {
            MessageRole::Agent
        } else {
            MessageRole::User
        };
        let body = AgentMessage::new(role, vec![MessagePart::Data(large_json.clone())])?;
        events.push(agent_event_value(&AgentEvent::new(
            seq,
            u64::from(seq) * 10,
            AgentEventBody::Message(body),
        )));
    }
    let question = AgentMessage::new(
        MessageRole::Agent,
        vec![MessagePart::Text("Final question?".into())],
    )?;
    let reply = AgentMessage::new(
        MessageRole::User,
        vec![MessagePart::Text("Latest user reply".into())],
    )?;
    events.push(agent_event_value(&AgentEvent::new(
        130,
        3_000,
        AgentEventBody::Message(question),
    )));
    events.push(agent_event_value(&AgentEvent::new(
        131,
        4_000,
        AgentEventBody::Message(reply),
    )));
    events.push(agent_event_value(&AgentEvent::new(
        132,
        5_000,
        AgentEventBody::State(AgentTaskState::Waiting, None),
    )));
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
    let before = crate::a2a::mapping::message_conversions();
    let shown = task(
        served,
        &id.to_string(),
        Detail {
            history: Some(1),
            artifacts: false,
        },
    )
    .await
    .map_err(|refusal| refusal.0)?;
    let conversions = crate::a2a::mapping::message_conversions() - before;

    // Then: only the single history message and the waiting prompt were converted.
    assert!(
        conversions <= 2,
        "expected <= 2 message conversions for historyLength=1, got {conversions}"
    );
    assert_eq!(
        shown.pointer("/history/0/parts/0/text"),
        Some(&json!("Latest user reply"))
    );
    assert_eq!(
        shown.get("history").and_then(Value::as_array).map(Vec::len),
        Some(1)
    );
    assert_eq!(
        shown.pointer("/status/message/parts/0/text"),
        Some(&json!("Final question?"))
    );
    Ok(())
}
