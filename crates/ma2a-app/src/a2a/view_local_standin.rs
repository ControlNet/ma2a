//! Local IPC stand-in daemon for A2A local task view and streaming tests.

use std::{
    fs::File,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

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

use crate::test_daemon::TestResult;

pub(crate) struct LocalStandIn {
    pub(crate) state_dir: std::path::PathBuf,
    pub(crate) paths: IpcPaths,
    serving: JoinHandle<()>,
    _lock: File,
}

impl LocalStandIn {
    pub(crate) fn start(details: Value, events: Vec<Value>) -> TestResult<Self> {
        Self::start_with(vec![details], events)
    }

    pub(crate) fn start_with(details_sequence: Vec<Value>, events: Vec<Value>) -> TestResult<Self> {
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
