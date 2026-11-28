//! Verifies the IPC frame decoder and server enforce the request bounds advertised by the schema.

use std::sync::Arc;

use ma2a_core::ProtocolError;
use serde_json::{Value, json};

use crate::{
    Runtime, api,
    current_user::CurrentUserRuntime,
    ipc::{
        IpcError, IpcPaths, LocalApiServer, ServerExit,
        framing::{FrameRef, read_reply, write_frame},
        platform,
    },
    web::{SystemClock, WebAuthConfig},
};
use ma2a_store::StoreConfig;

use super::{LiveServer, TempState, TestResult};

const REQUEST_ID: &str = "0102030405060708090a0b0c0d0e0f10";
const TASK_ID: &str = "f0e1d2c3b4a5968778695a4b3c2d1e0f";

fn schema_bounds() -> TestResult<(usize, usize, usize)> {
    let schema: Value = serde_json::from_str(api::LOCAL_API_SCHEMA_JSON)?;
    let default_bound = usize::try_from(
        schema
            .pointer("/bounds/request_bytes")
            .and_then(Value::as_u64)
            .ok_or("missing bounds.request_bytes")?,
    )?;
    let exceptions = schema
        .pointer("/bounds/request_bytes_exceptions")
        .and_then(Value::as_object)
        .ok_or("missing bounds.request_bytes_exceptions")?;
    let submit_bound = usize::try_from(
        exceptions
            .get("agent_task_submit")
            .and_then(Value::as_u64)
            .ok_or("missing agent_task_submit exception")?,
    )?;
    let send_bound = usize::try_from(
        exceptions
            .get("agent_task_send")
            .and_then(Value::as_u64)
            .ok_or("missing agent_task_send exception")?,
    )?;
    Ok((default_bound, submit_bound, send_bound))
}

async fn send_frame(
    paths: &IpcPaths,
    (correlation, payload, maximum): (u64, &[u8], usize),
) -> Result<Value, IpcError> {
    let mut stream = platform::connect(paths).await?;
    write_frame(
        &mut stream,
        FrameRef {
            correlation,
            payload,
            maximum,
        },
    )
    .await?;
    let reply = read_reply(&mut stream, api::MAX_LOCAL_RESPONSE_BYTES).await?;
    serde_json::from_slice(&reply.payload).map_err(|_| IpcError::InvalidFrame)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipc_frame_decoder_matches_schema_request_bounds() -> TestResult {
    let (default_bound, submit_bound, send_bound) = schema_bounds()?;

    let state = TempState::new_named("ipc-request-bounds")?;
    let runtime = Runtime::start(StoreConfig::new(&state.0)).await?;
    let control = CurrentUserRuntime::open_at(
        &state.0,
        Arc::new(SystemClock::default()),
        WebAuthConfig::default(),
    )
    .await?;
    let paths = IpcPaths::new(&state.0)?;
    let server =
        LocalApiServer::bind_for_launch(paths.clone(), runtime.handle(), control, None).await?;
    let live_server = LiveServer::spawn(server);

    // Valid escaped Agent messages exceeding default_bound pass frame decoding and dispatch.
    let content = "\t".repeat(12_000);
    let submit = json!({
        "version": 1,
        "operation": "agent_task_submit",
        "request_id": REQUEST_ID,
        "agent": "missing",
        "message": {"role": "user", "parts": [{"kind": "text", "content": content}]},
    })
    .to_string();
    let send = json!({
        "version": 1,
        "operation": "agent_task_send",
        "request_id": REQUEST_ID,
        "task_id": TASK_ID,
        "message": {"role": "user", "parts": [{"kind": "text", "content": content}]},
    })
    .to_string();
    for (payload, bound) in [(submit, submit_bound), (send, send_bound)] {
        assert!(payload.len() > default_bound && payload.len() <= bound);
        let value = send_frame(&paths, (1, payload.as_bytes(), bound)).await?;
        assert_eq!(
            value.get("error").and_then(Value::as_str),
            Some(ProtocolError::NOT_FOUND.name()),
            "escaped agent frame should reach dispatch, got {value}"
        );
    }

    // Ordinary commands above default_bound are rejected by command decoding.
    let ordinary = format!(
        r#"{{"version":1,"operation":"status"}}{}"#,
        " ".repeat(default_bound)
    );
    let value = send_frame(&paths, (2, ordinary.as_bytes(), submit_bound)).await?;
    assert_eq!(
        value.get("error").and_then(Value::as_str),
        Some(ProtocolError::INVALID_INPUT.name())
    );

    // Frames exceeding the maximum advertised bound are rejected at frame decoding.
    let oversized = submit_bound.max(send_bound) + 1;
    let huge = vec![b' '; oversized];
    assert!(matches!(
        send_frame(&paths, (3, &huge, oversized)).await,
        Err(IpcError::Io(_))
    ));

    assert_eq!(live_server.cancel().await?, ServerExit::Cancelled);
    runtime.shutdown().await?;
    Ok(())
}
