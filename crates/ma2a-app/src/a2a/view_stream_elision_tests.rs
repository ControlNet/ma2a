//! Stream opening and multi-turn elided-prompt parity with `GetTask`.

use ma2a_core::service::{
    AgentEvent, AgentEventBody, AgentMessage, AgentTaskDetails, AgentTaskId, AgentTaskState,
    MessagePart, MessageRole,
};
use ma2a_runtime::api::{agent_event_value, agent_task_details_value};
use serde_json::{Value, json};

use super::standin::stream_and_snapshot;
use crate::{
    a2a::stream::Lifecycle,
    test_daemon::{TestResult, summary},
};

fn details_at(
    (id, input): (AgentTaskId, &AgentMessage),
    (state, last_seq, changed_ms): (AgentTaskState, u32, u64),
) -> TestResult<Value> {
    let mut item = summary(id, "lead")?;
    (item.state, item.last_seq, item.changed_ms) = (state, last_seq, changed_ms);
    Ok(agent_task_details_value(&AgentTaskDetails::new(
        item,
        input.clone(),
    )))
}

fn state_ev(seq: u32, at_ms: u64, state: AgentTaskState) -> Value {
    agent_event_value(&AgentEvent::new(
        seq,
        at_ms,
        AgentEventBody::State(state, None),
    ))
}

fn msg_ev(seq: u32, at_ms: u64, message: AgentMessage) -> Value {
    agent_event_value(&AgentEvent::new(
        seq,
        at_ms,
        AgentEventBody::Message(message),
    ))
}

#[tokio::test]
async fn opening_running_snapshot_after_elided_message_carries_prompt_elided() -> TestResult {
    // Given: a task whose opening Running snapshot at seq 2 already includes an elided Agent
    // message, followed only by a Waiting state event at seq 3.
    let id = AgentTaskId::from_bytes([14; 16]);
    let input = AgentMessage::new(MessageRole::User, vec![MessagePart::Text("start".into())])?;
    let elided_question = AgentMessage::new(
        MessageRole::Agent,
        vec![MessagePart::Text("\t".repeat(12_000))],
    )?;
    let events = vec![
        state_ev(1, 1_000, AgentTaskState::Running),
        msg_ev(2, 2_000, elided_question),
        state_ev(3, 3_000, AgentTaskState::Waiting),
    ];
    let elided = events.get(1).ok_or("missing elided event")?;
    assert_eq!(elided.get("message"), Some(&Value::Null));
    assert_eq!(elided.get("message_elided"), Some(&json!(true)));
    let running_details = details_at((id, &input), (AgentTaskState::Running, 2, 1_000))?;
    let waiting_details = details_at((id, &input), (AgentTaskState::Waiting, 3, 3_000))?;

    for history in [None, Some(0)] {
        // When: opening the stream at seq 2 and comparing its Waiting update with GetTask.
        let (frames, snapshot) = stream_and_snapshot(
            vec![running_details.clone(), waiting_details.clone()],
            events.clone(),
            Lifecycle {
                id: json!(1),
                method: "SendStreamingMessage",
                task: id.to_string(),
                history,
                until_waiting: true,
                sent_at: None,
            },
        )
        .await?;

        // Then: the stream's Waiting update matches GetTask with promptElided=true.
        let first = frames.first().ok_or("missing opening frame")?;
        let last = frames.last().ok_or("missing final frame")?;
        assert_eq!(
            first.pointer("/result/task/status/state"),
            Some(&json!("TASK_STATE_WORKING"))
        );
        assert_eq!(
            first.pointer("/result/task/metadata/ma2a/promptElided"),
            Some(&json!(false))
        );
        assert_eq!(
            snapshot.pointer("/status/state"),
            Some(&json!("TASK_STATE_INPUT_REQUIRED"))
        );
        assert_eq!(snapshot.pointer("/status/message"), None);
        assert_eq!(
            snapshot.pointer("/metadata/ma2a/promptElided"),
            Some(&json!(true))
        );
        assert_eq!(
            last.pointer("/result/statusUpdate/status/state"),
            Some(&json!("TASK_STATE_INPUT_REQUIRED"))
        );
        assert_eq!(last.pointer("/result/statusUpdate/status/message"), None);
        assert_eq!(
            last.pointer("/result/statusUpdate/metadata/ma2a/promptElided"),
            snapshot.pointer("/metadata/ma2a/promptElided"),
            "history={history:?}: live statusUpdate disagreed with GetTask: {last}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn opening_running_snapshot_after_agent_message_delivers_question_on_wait() -> TestResult {
    // Given: a task whose opening Running snapshot at seq 2 already includes a short non-elided
    // Agent question, followed only by a standalone Waiting state event at seq 3.
    let id = AgentTaskId::from_bytes([16; 16]);
    let input = AgentMessage::new(MessageRole::User, vec![MessagePart::Text("start".into())])?;
    let question = AgentMessage::new(
        MessageRole::Agent,
        vec![MessagePart::Text("Which format?".into())],
    )?;
    let events = vec![
        state_ev(1, 1_000, AgentTaskState::Running),
        msg_ev(2, 2_000, question),
        state_ev(3, 3_000, AgentTaskState::Waiting),
    ];
    let running_details = details_at((id, &input), (AgentTaskState::Running, 2, 1_000))?;
    let waiting_details = details_at((id, &input), (AgentTaskState::Waiting, 3, 3_000))?;

    // When: opening a zero-history stream at seq 2 and waiting for INPUT_REQUIRED.
    let (frames, snapshot) = stream_and_snapshot(
        vec![running_details.clone(), waiting_details.clone()],
        events.clone(),
        Lifecycle {
            id: json!(1),
            method: "SendStreamingMessage",
            task: id.to_string(),
            history: Some(0),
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
    assert_eq!(first.pointer("/result/task/history"), Some(&json!([])));
    assert_eq!(
        last.pointer("/result/statusUpdate/status/state"),
        Some(&json!("TASK_STATE_INPUT_REQUIRED"))
    );
    assert_eq!(
        last.pointer("/result/statusUpdate/status/message/parts/0/text"),
        Some(&json!("Which format?")),
        "zero-history stream closed on INPUT_REQUIRED without delivering question: {last}"
    );
    assert_eq!(
        last.pointer("/result/statusUpdate/status/message"),
        snapshot.pointer("/status/message")
    );
    assert_eq!(
        last.pointer("/result/statusUpdate/metadata/ma2a/promptElided"),
        None
    );

    // And with full history, the opening frame already delivered it and the update does not repeat it.
    let (full_frames, _) = stream_and_snapshot(
        vec![running_details, waiting_details],
        events,
        Lifecycle {
            id: json!(1),
            method: "SendStreamingMessage",
            task: id.to_string(),
            history: None,
            until_waiting: true,
            sent_at: None,
        },
    )
    .await?;
    let full_first = full_frames.first().ok_or("missing full opening frame")?;
    let full_last = full_frames.last().ok_or("missing full final frame")?;
    assert_eq!(
        full_first.pointer("/result/task/history/1/parts/0/text"),
        Some(&json!("Which format?"))
    );
    assert_eq!(
        full_last.pointer("/result/statusUpdate/status/message"),
        None
    );
    Ok(())
}

#[tokio::test]
async fn running_transition_without_new_agent_message_matches_get_task_prompt_elided() -> TestResult
{
    // Given: a task that waited after an elided Agent message at seq 2, resumed Running at seq 5,
    // and waited again at seq 6 without emitting a new Agent message before completing at seq 7.
    let id = AgentTaskId::from_bytes([15; 16]);
    let input = AgentMessage::new(MessageRole::User, vec![MessagePart::Text("start".into())])?;
    let elided_question = AgentMessage::new(
        MessageRole::Agent,
        vec![MessagePart::Text("\t".repeat(12_000))],
    )?;
    let reply = AgentMessage::new(MessageRole::User, vec![MessagePart::Text("again".into())])?;
    let events = vec![
        state_ev(1, 1_000, AgentTaskState::Running),
        msg_ev(2, 2_000, elided_question),
        state_ev(3, 3_000, AgentTaskState::Waiting),
        msg_ev(4, 4_000, reply),
        state_ev(5, 5_000, AgentTaskState::Running),
        state_ev(6, 6_000, AgentTaskState::Waiting),
        state_ev(7, 7_000, AgentTaskState::Completed),
    ];
    // When: subscribing at seq 3 and reading GetTask at seq 6.
    let (frames, snapshot) = stream_and_snapshot(
        vec![
            details_at((id, &input), (AgentTaskState::Waiting, 3, 3_000))?,
            details_at((id, &input), (AgentTaskState::Completed, 7, 7_000))?,
            details_at((id, &input), (AgentTaskState::Waiting, 6, 6_000))?,
        ],
        events,
        Lifecycle {
            id: json!(1),
            method: "SubscribeToTask",
            task: id.to_string(),
            history: None,
            until_waiting: false,
            sent_at: None,
        },
    )
    .await?;

    // Then: the second INPUT_REQUIRED statusUpdate agrees with GetTask on promptElided.
    let waiting_update = frames
        .iter()
        .find(|frame| {
            frame.pointer("/result/statusUpdate/status/state")
                == Some(&json!("TASK_STATE_INPUT_REQUIRED"))
        })
        .ok_or("missing second INPUT_REQUIRED statusUpdate")?;
    assert_eq!(
        snapshot.pointer("/metadata/ma2a/promptElided"),
        Some(&json!(true))
    );
    assert_eq!(
        waiting_update.pointer("/result/statusUpdate/metadata/ma2a/promptElided"),
        snapshot.pointer("/metadata/ma2a/promptElided"),
        "second waiting update disagreed with GetTask: {waiting_update}"
    );
    Ok(())
}
