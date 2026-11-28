//! `ListTasks` response byte budget and single-oversized-task pagination.

use std::fs::File;

use ma2a_core::service::{AgentId, AgentTaskId};
use ma2a_runtime::{
    api::{LOCAL_API_VERSION, MAX_LOCAL_REQUEST_BYTES},
    ipc::IpcPaths,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    task::JoinHandle,
};

use super::list_with_budget;
use crate::a2a::{
    backend::{Backend, Route},
    view::Served,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[path = "list_envelope_tests.rs"]
mod envelope_tests;

pub(super) struct LocalStandIn {
    pub(super) state_dir: std::path::PathBuf,
    pub(super) paths: IpcPaths,
    serving: JoinHandle<()>,
    _lock: File,
}

impl LocalStandIn {
    pub(super) fn start(count: u8, message_bytes: usize) -> TestResult<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce)?;
        let state_dir = std::env::temp_dir().join(format!(
            "ma2a-list-budget-{:016x}",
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
        let serving = tokio::spawn(serve_local(listener, count, message_bytes));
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

const fn task_id(byte: u8) -> AgentTaskId {
    AgentTaskId::from_bytes([byte; 16])
}

fn summary_json(byte: u8) -> Value {
    json!({
        "task_id": task_id(byte).to_string(),
        "agent": "worker",
        "creator_endpoint_id": "01".repeat(32),
        "request_id": "09".repeat(16),
        "state": "completed",
        "last_seq": 2,
        "created_at_ms": 1_000,
        "started_at_ms": 1_000,
        "ended_at_ms": 2_000,
        "changed_at_ms": 2_000,
    })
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

async fn serve_local(listener: UnixListener, count: u8, message_bytes: usize) {
    let body = "x".repeat(message_bytes);
    let summaries: Vec<Value> = (1..=count).map(summary_json).collect();
    while let Ok((mut stream, _)) = listener.accept().await {
        let Ok((correlation, request)) = read_frame(&mut stream).await else {
            continue;
        };
        let answer = match request.get("operation").and_then(Value::as_str) {
            Some("handshake") => json!({
                "version": LOCAL_API_VERSION, "request_id": null, "revision": 1,
                "result": {"type": "handshake", "payload": {}},
            }),
            Some("agent_task_list") => json!({
                "version": LOCAL_API_VERSION, "request_id": null, "revision": 1,
                "result": {"type": "agent_tasks", "payload": {
                    "tasks": summaries,
                    "next": null,
                }},
            }),
            Some("agent_task_inspect") => {
                let id = request.get("task_id").and_then(Value::as_str).unwrap_or("");
                let byte = (1..=count)
                    .find(|byte| task_id(*byte).to_string() == id)
                    .unwrap_or(1);
                json!({
                    "version": LOCAL_API_VERSION, "request_id": null, "revision": 1,
                    "result": {"type": "agent_task", "payload": {
                        "task": summary_json(byte),
                        "input": {"role": "user", "parts": [{"kind": "text", "content": body}]},
                        "result": {"role": "agent", "parts": [{"kind": "text", "content": body}]},
                        "artifacts": [],
                    }},
                })
            }
            Some("agent_task_events") => json!({
                "version": LOCAL_API_VERSION, "request_id": null, "revision": 1,
                "result": {"type": "agent_task_events", "payload": {
                    "events": [
                        {"seq": 1, "at_ms": 1_500, "kind": "message", "message": {"role": "agent", "parts": [{"kind": "text", "content": body}]}, "message_elided": false},
                        {"seq": 2, "at_ms": 2_000, "kind": "state", "state": "completed", "message": null, "message_elided": false},
                    ],
                    "more": false,
                }},
            }),
            _ => {
                json!({"version": LOCAL_API_VERSION, "request_id": null, "error": "invalid_input"})
            }
        };
        let _written = write_frame(&mut stream, correlation, &answer).await;
    }
}

async fn collect_pages(served: Served<'_>, budget: usize) -> TestResult<Vec<(Vec<String>, usize)>> {
    let mut pages = Vec::new();
    let mut token = String::new();
    let id = json!(1);
    for _ in 0..10 {
        let params = json!({"historyLength": 10, "pageSize": 100, "pageToken": token});
        let page = list_with_budget(served, &params, (&id, budget))
            .await
            .map_err(|error| error.message)?;
        let encoded_len = serde_json::to_vec(&crate::a2a::rpc::success(&id, &page))?.len();
        let ids: Vec<String> = page
            .get("tasks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|task| task.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        pages.push((ids, encoded_len));
        page.get("nextPageToken")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .clone_into(&mut token);
        if token.is_empty() {
            return Ok(pages);
        }
    }
    Err("listing did not terminate".into())
}

#[tokio::test]
async fn listing_bounds_serialized_page_size_and_advances_single_oversized_tasks() -> TestResult {
    // Given: four valid tasks whose histories make each task ~1.5 KiB serialized.
    let daemon = LocalStandIn::start(4, 400)?;
    let backend = Backend {
        state_dir: daemon.state_dir.clone(),
        paths: daemon.paths.clone(),
    };
    let route = Route::Local(AgentId::new("worker")?);
    let served = Served {
        backend: &backend,
        route: &route,
        base: "http://127.0.0.1",
    };

    // When: listing with a small 3,000-byte budget (fits 1 task per page) and a 5,000-byte budget (fits 2).
    let single = collect_pages(served, 3_000).await?;
    assert_eq!(single.len(), 4, "expected 4 pages of 1 task: {single:?}");
    for (ids, bytes) in &single {
        assert_eq!(ids.len(), 1);
        assert!(*bytes <= 3_000, "page exceeded 3,000-byte budget: {bytes}");
    }
    let collected_single: Vec<String> = single.into_iter().flat_map(|(ids, _)| ids).collect();
    assert_eq!(
        collected_single,
        (1..=4)
            .map(|byte| task_id(byte).to_string())
            .collect::<Vec<_>>()
    );

    let paired = collect_pages(served, 5_000).await?;
    assert_eq!(paired.len(), 2, "expected 2 pages of 2 tasks: {paired:?}");
    for (ids, bytes) in &paired {
        assert_eq!(ids.len(), 2);
        assert!(*bytes <= 5_000, "page exceeded 5,000-byte budget: {bytes}");
    }
    let collected_paired: Vec<String> = paired.into_iter().flat_map(|(ids, _)| ids).collect();
    assert_eq!(collected_paired, collected_single);

    // Even when one task alone exceeds a 200-byte budget, pagination returns one task per page
    // and visits every matching task in order.
    let over_budget = collect_pages(served, 200).await?;
    assert_eq!(over_budget.len(), 4);
    let collected_over: Vec<String> = over_budget.into_iter().flat_map(|(ids, _)| ids).collect();
    assert_eq!(collected_over, collected_single);
    Ok(())
}
