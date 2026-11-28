//! Local waiting-task views: eliding an oversized second question never surfaces an earlier one.

use std::{
    fs::File,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use ma2a_core::service::{
    AgentEvent, AgentEventBody, AgentId, AgentMessage, AgentTaskDetails, AgentTaskId,
    AgentTaskState, MessagePart, MessageRole,
};
use ma2a_runtime::{
    api::{
        LOCAL_API_VERSION, MAX_LOCAL_REQUEST_BYTES, agent_event_value, agent_task_details_value,
    },
    ipc::IpcPaths,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    task::JoinHandle,
};

use super::{Served, task};
use crate::{
    a2a::{
        backend::{Backend, Route},
        mapping::Detail,
        stream::{Lifecycle, Owned, respond},
    },
    test_daemon::{TestResult, summary},
};

#[path = "view_history_tests.rs"]
mod history_tests;

pub(super) struct LocalStandIn {
    pub(super) state_dir: std::path::PathBuf,
    pub(super) paths: IpcPaths,
    serving: JoinHandle<()>,
    _lock: File,
}

impl LocalStandIn {
    pub(super) fn start(details: Value, events: Vec<Value>) -> TestResult<Self> {
        Self::start_with(vec![details], events)
    }

    pub(super) fn start_with(details_sequence: Vec<Value>, events: Vec<Value>) -> TestResult<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce)?;
        let state_dir = std::env::temp_dir().join(format!(
            "ma2a-view-local-{:016x}",
            u64::from_le_bytes(nonce)
        ));
        std::fs::create_dir(&state_dir)?;
        ma2a_store::protect_private_directory(&state_dir, "test state directory")?;
        let paths = IpcPaths::new(&state_dir)?;
        paths.prepare()?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(paths.lock_path())?;
        lock.lock()?;
        let listener = UnixListener::bind(paths.socket_path())?;
        let serving = tokio::spawn(serve_local(listener, details_sequence, events));
        Ok(Self {
            state_dir,
            paths,
            serving,
            _lock: lock,
        })
    }
}

impl Drop for LocalStandIn {
    fn drop(&mut self) {
        self.serving.abort();
        let _removed = std::fs::remove_dir_all(&self.state_dir);
    }
}

async fn read_frame(stream: &mut UnixStream) -> TestResult<(u64, Value)> {
    let mut header = [0_u8; 12];
    stream.read_exact(&mut header).await?;
    let (length, correlation) = header.split_at(4);
    let length = usize::try_from(u32::from_be_bytes(length.try_into()?))?;
    if length > MAX_LOCAL_REQUEST_BYTES {
        return Err("request too large".into());
    }
    let mut payload = vec![0_u8; length];
    stream.read_exact(&mut payload).await?;
    Ok((
        u64::from_be_bytes(correlation.try_into()?),
        serde_json::from_slice(&payload)?,
    ))
}

async fn write_frame(stream: &mut UnixStream, correlation: u64, answer: &Value) -> TestResult {
    let payload = serde_json::to_vec(answer)?;
    let mut frame = u32::try_from(payload.len())?.to_be_bytes().to_vec();
    frame.extend_from_slice(&correlation.to_be_bytes());
    frame.extend_from_slice(&payload);
    stream.write_all(&frame).await?;
    Ok(())
}

async fn serve_local(listener: UnixListener, details_sequence: Vec<Value>, events: Vec<Value>) {
    let inspect_calls = Arc::new(AtomicUsize::new(0));
    while let Ok((mut stream, _)) = listener.accept().await {
        let Ok((correlation, request)) = read_frame(&mut stream).await else {
            continue;
        };
        let answer = match request.get("operation").and_then(Value::as_str) {
            Some("handshake") => json!({
                "version": LOCAL_API_VERSION, "request_id": null, "revision": 1,
                "result": {"type": "handshake", "payload": {}},
            }),
            Some("agent_task_inspect") => {
                let index = inspect_calls.fetch_add(1, Ordering::Relaxed);
                let details = details_sequence
                    .get(index)
                    .or_else(|| details_sequence.last())
                    .cloned()
                    .unwrap_or(Value::Null);
                json!({
                    "version": LOCAL_API_VERSION, "request_id": null, "revision": 1,
                    "result": {"type": "agent_task", "payload": details},
                })
            }
            Some("agent_task_events") => {
                let after = request.get("after").and_then(Value::as_u64).unwrap_or(0);
                let mut rest: Vec<Value> = events
                    .iter()
                    .filter(|event| event.get("seq").and_then(Value::as_u64).unwrap_or(0) > after)
                    .cloned()
                    .collect();
                let more = rest.len() > 64;
                rest.truncate(64);
                json!({
                    "version": LOCAL_API_VERSION, "request_id": null, "revision": 1,
                    "result": {"type": "agent_task_events", "payload": {
                        "events": rest,
                        "more": more,
                    }},
                })
            }
            _ => {
                json!({"version": LOCAL_API_VERSION, "request_id": null, "error": "invalid_input"})
            }
        };
        let _written = write_frame(&mut stream, correlation, &answer).await;
    }
}

fn two_waits_fixture(
    first_answer: &str,
    second_question: &str,
) -> TestResult<(AgentTaskId, Value, Vec<Value>)> {
    let id = AgentTaskId::from_bytes([9; 16]);
    let mut item = summary(id, "lead")?;
    (item.state, item.last_seq, item.changed_ms) = (AgentTaskState::Waiting, 7, 5_000);
    let input = AgentMessage::new(MessageRole::User, vec![MessagePart::Text("start".into())])?;
    let details = agent_task_details_value(&AgentTaskDetails::new(item, input));
    let q1 = AgentMessage::new(
        MessageRole::Agent,
        vec![MessagePart::Text("First question?".into())],
    )?;
    let answer = ma2a_core::service::AgentMessage::new(
        MessageRole::User,
        vec![MessagePart::Text(first_answer.to_owned())],
    )?;
    let q2 = AgentMessage::new(
        MessageRole::Agent,
        vec![MessagePart::Text(second_question.to_owned())],
    )?;
    let msg = |seq, at_ms, body| {
        agent_event_value(&AgentEvent::new(seq, at_ms, AgentEventBody::Message(body)))
    };
    let st = |seq, at_ms, s| {
        agent_event_value(&AgentEvent::new(seq, at_ms, AgentEventBody::State(s, None)))
    };
    let events = vec![
        st(1, 1_100, AgentTaskState::Running),
        msg(2, 1_200, q1),
        st(3, 1_300, AgentTaskState::Waiting),
        msg(4, 2_000, answer),
        st(5, 2_100, AgentTaskState::Running),
        msg(6, 4_900, q2),
        st(7, 5_000, AgentTaskState::Waiting),
    ];
    Ok((id, details, events))
}

#[tokio::test]
async fn an_elided_second_question_never_falls_back_to_the_first() -> TestResult {
    // Given: a local task with two waits where the second Agent message fits the 12 KiB
    // AgentMessage limit but crosses the 20,480-byte JSON view cap after escaping.
    let escaped_over_cap = "\t".repeat(12_000);
    let (id, details, events) = two_waits_fixture("First answer", &escaped_over_cap)?;
    let fifth = events.get(5).ok_or("missing sixth event")?;
    assert_eq!(fifth.get("message"), Some(&Value::Null));
    assert_eq!(fifth.get("message_elided"), Some(&json!(true)));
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

    // When: projecting full history, zero history, and the opening stream frame.
    let full = task(
        served,
        &id.to_string(),
        Detail {
            history: None,
            artifacts: true,
        },
    )
    .await
    .map_err(|refusal| refusal.0)?;
    let zero = task(
        served,
        &id.to_string(),
        Detail {
            history: Some(0),
            artifacts: true,
        },
    )
    .await
    .map_err(|refusal| refusal.0)?;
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
    let opening: Value = serde_json::from_str(
        String::from_utf8(bytes.to_vec())?
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .ok_or("no opening SSE frame")?,
    )?;
    let opening_task = opening
        .pointer("/result/task")
        .ok_or("missing opening task")?;

    // Then: none of them show the first question, and all explicitly mark promptElided.
    for shown in [&full, &zero, opening_task] {
        assert_eq!(
            shown.pointer("/status/state"),
            Some(&json!("TASK_STATE_INPUT_REQUIRED"))
        );
        assert_eq!(
            shown.pointer("/status/message"),
            None,
            "must not fall back to earlier question: {shown}"
        );
        assert_eq!(
            shown.pointer("/metadata/ma2a/promptElided"),
            Some(&json!(true)),
            "must report promptElided: {shown}"
        );
    }
    assert_eq!(zero.get("history"), Some(&json!([])));
    Ok(())
}
