use std::sync::Arc;

use crate::{
    Runtime,
    api::{self, ApiResponse, CommandResult, RuntimeStatusView},
    current_user::CurrentUserRuntime,
    ipc::{IpcError, IpcPaths, LocalApiClient, ServerExit},
    web::{SystemClock, WebAuthConfig},
};
use ma2a_core::ProtocolError;
use ma2a_store::{MutationReplayRecord, MutationReplayRequest, StoreConfig};

use super::LocalApiServer;

#[path = "server_tests/agent_artifacts.rs"]
mod agent_artifacts;
#[path = "server_tests/agent_lifecycle.rs"]
mod agent_lifecycle;
#[path = "server_tests/agent_revisions.rs"]
mod agent_revisions;
#[path = "server_tests/committed_response.rs"]
mod committed_response;
#[path = "server_tests/concurrent_replay.rs"]
mod concurrent_replay;
#[path = "server_tests/control_sync_peers.rs"]
mod control_sync_peers;
#[path = "server_tests/control_sync_waiters.rs"]
mod control_sync_waiters;
#[path = "server_tests/failed_replay.rs"]
mod failed_replay;
#[path = "server_tests/grant_refusals.rs"]
mod grant_refusals;
#[path = "server_tests/handshake.rs"]
mod handshake;
#[path = "server_tests/hosted.rs"]
mod hosted;
#[path = "server_tests/hosted_calls.rs"]
mod hosted_calls;
#[path = "server_tests/invite_refusals.rs"]
mod invite_refusals;
#[path = "server_tests/large_snapshot.rs"]
mod large_snapshot;
#[path = "server_tests/lifecycle.rs"]
mod lifecycle;
#[path = "server_tests/mutation_failure_table.rs"]
mod mutation_failure_table;
#[path = "server_tests/no_effect_refusals.rs"]
mod no_effect_refusals;
#[path = "server_tests/pending_replay.rs"]
mod pending_replay;
#[path = "server_tests/process_delete.rs"]
mod process_delete;
#[path = "server_tests/process_mutations.rs"]
mod process_mutations;
#[path = "server_tests/read_revisions.rs"]
mod read_revisions;
#[path = "server_tests/relay_public_fallback.rs"]
mod relay_public_fallback;
#[path = "server_tests/remote_mutations.rs"]
mod remote_mutations;
#[path = "server_tests/request_bounds.rs"]
mod request_bounds;
#[path = "server_tests/services.rs"]
mod services;
#[path = "server_tests/space_leave.rs"]
mod space_leave;
#[path = "server_tests/space_leave_outcomes.rs"]
mod space_leave_outcomes;
#[path = "server_tests/space_leave_refusals.rs"]
mod space_leave_refusals;
#[path = "server_tests/space_redeem_crash.rs"]
mod space_redeem_crash;
#[path = "server_tests/space_redeem_full.rs"]
mod space_redeem_full;
#[path = "server_tests/space_redeem_history_full.rs"]
mod space_redeem_history_full;
#[path = "server_tests/space_redeem_lost_expire.rs"]
mod space_redeem_lost_expire;
#[path = "server_tests/space_redeem_owner_address.rs"]
mod space_redeem_owner_address;
#[path = "server_tests/space_redeem_post_commit.rs"]
mod space_redeem_post_commit;
#[path = "server_tests/space_redeem_retry.rs"]
mod space_redeem_retry;
#[path = "server_tests/space_redeem_support.rs"]
mod space_redeem_support;
#[path = "server_tests/space_redeem_uncertain.rs"]
mod space_redeem_uncertain;
#[path = "server_tests/stream_plane.rs"]
mod stream_plane;
#[path = "server_tests/stream_plane_disconnect.rs"]
mod stream_plane_disconnect;
#[path = "server_tests/support.rs"]
mod support;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

use support::{LiveServer, TempState};

const PEER_ENDPOINT_ID: &str = "5866666666666666666666666666666666666666666666666666666666666666";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicting_shutdown_request_keeps_live_server_available() -> TestResult {
    // Given
    let state = TempState::new()?;
    let runtime = Runtime::start(StoreConfig::new(&state.0)).await?;
    let control = CurrentUserRuntime::open_at(
        &state.0,
        Arc::new(SystemClock::default()),
        WebAuthConfig::default(),
    )
    .await?;
    let paths = IpcPaths::new(&state.0)?;
    let handle = runtime.handle();
    let server =
        LocalApiServer::bind_for_launch(paths.clone(), handle.clone(), control, None).await?;
    let seeded = api::decode_command(
        br#"{"version":1,"operation":"space_create","request_id":"01010101010101010101010101010101","name":"seed"}"#,
    )?;
    let request_id = seeded.request_id().ok_or("seed request id missing")?;
    let response = api::encode_response(&ApiResponse::new(
        Some(request_id),
        0,
        CommandResult::shutting_down(),
    ))?;
    let fingerprint = api::command_fingerprint(&seeded)?;
    let request = MutationReplayRequest::new(request_id, fingerprint);
    assert_eq!(
        handle.admit_mutation_replay(request, false).await?,
        ma2a_store::MutationReplayAdmission::Proceed {
            retryable_fence: false,
        }
    );
    handle
        .record_mutation_replay(MutationReplayRecord::new(request, 0, response)?)
        .await?;
    let live_server = LiveServer::spawn(server);
    let client = LocalApiClient::new(paths);
    client.probe().await?;
    let conflicting = api::decode_command(
        br#"{"version":1,"operation":"graceful_shutdown","request_id":"01010101010101010101010101010101"}"#,
    )?;

    // When
    let rejected = client.call(&conflicting).await?;

    // Then
    let rejected_value: serde_json::Value = serde_json::from_slice(&rejected)?;
    assert_eq!(
        rejected_value
            .get("error")
            .and_then(serde_json::Value::as_str),
        Some(ProtocolError::CONFLICT.name())
    );
    let status = api::decode_command(br#"{"version":1,"operation":"status"}"#)?;
    let status_response = client.call(&status).await?;
    let status_value: serde_json::Value = serde_json::from_slice(&status_response)?;
    let expected_status_type = CommandResult::status(RuntimeStatusView::new(0, true, false));
    assert_eq!(
        status_value
            .pointer("/result/type")
            .and_then(serde_json::Value::as_str),
        Some(expected_status_type.result_type())
    );
    // A retained shutdown response is a response replay, not a new shutdown.
    client.call(&seeded).await?;
    client.probe().await?;
    assert_eq!(live_server.cancel().await?, ServerExit::Cancelled);
    let shutdown = runtime.shutdown().await?;
    assert_eq!(shutdown.joined_tasks(), 3);
    assert!(shutdown.endpoint_closed());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_mutation_replays_and_conflicts_after_runtime_restart() -> TestResult {
    // Given
    let state = TempState::new()?;
    let paths = IpcPaths::new(&state.0)?;
    let command = api::decode_command(
        br#"{"version":1,"operation":"space_create","request_id":"02020202020202020202020202020202","name":"durable"}"#,
    )?;
    let first_runtime = Runtime::start(StoreConfig::new(&state.0)).await?;
    let first_control = CurrentUserRuntime::open_at(
        &state.0,
        Arc::new(SystemClock::default()),
        WebAuthConfig::default(),
    )
    .await?;
    let first_server = LiveServer::spawn(
        LocalApiServer::bind_for_launch(paths.clone(), first_runtime.handle(), first_control, None)
            .await?,
    );
    let first_client = LocalApiClient::new(paths.clone());
    first_client.probe().await?;
    let committed = first_client.call(&command).await?;
    assert_eq!(first_server.cancel().await?, ServerExit::Cancelled);
    paths.remove_stale_endpoint()?;
    first_runtime.shutdown().await?;
    let second_runtime = Runtime::start(StoreConfig::new(&state.0)).await?;
    let second_control = CurrentUserRuntime::open_at(
        &state.0,
        Arc::new(SystemClock::default()),
        WebAuthConfig::default(),
    )
    .await?;
    let second_server = LiveServer::spawn(
        LocalApiServer::bind_for_launch(
            paths.clone(),
            second_runtime.handle(),
            second_control,
            None,
        )
        .await?,
    );
    let second_client = LocalApiClient::new(paths);
    second_client.probe().await?;
    let conflict = api::decode_command(
        br#"{"version":1,"operation":"space_create","request_id":"02020202020202020202020202020202","name":"conflict"}"#,
    )?;

    // When
    let replayed = second_client.call(&command).await?;
    let rejected = second_client.call(&conflict).await?;

    // Then
    assert_eq!(replayed, committed);
    let rejected_value: serde_json::Value = serde_json::from_slice(&rejected)?;
    assert_eq!(
        rejected_value
            .get("error")
            .and_then(serde_json::Value::as_str),
        Some(ProtocolError::CONFLICT.name())
    );
    let snapshot = second_runtime.handle().snapshot().await?;
    assert_eq!(snapshot.spaces().len(), 1);
    assert_eq!(second_server.cancel().await?, ServerExit::Cancelled);
    second_runtime.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_sync_commands_report_no_peers_without_spaces() -> TestResult {
    // Given
    let state = TempState::new()?;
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
    let client = LocalApiClient::new(paths);
    client.probe().await?;
    let status = api::decode_command(
        format!(
            r#"{{"version":1,"operation":"control_sync_status","peer_endpoint_id":"{PEER_ENDPOINT_ID}"}}"#
        )
        .as_bytes(),
    )?;
    let trigger = api::decode_command(
        format!(
            r#"{{"version":1,"operation":"control_sync_trigger","request_id":"01010101010101010101010101010101","peer_endpoint_id":"{PEER_ENDPOINT_ID}"}}"#
        )
        .as_bytes(),
    )?;

    // When
    let status_response: serde_json::Value = serde_json::from_slice(&client.call(&status).await?)?;
    let trigger_response: serde_json::Value =
        serde_json::from_slice(&client.call(&trigger).await?)?;

    // Then
    assert_eq!(
        status_response
            .pointer("/result/type")
            .and_then(serde_json::Value::as_str),
        Some("control_sync_status")
    );
    assert_eq!(
        status_response.pointer("/result/payload"),
        Some(&serde_json::json!({ "peer_endpoint_ids": [] }))
    );
    assert_eq!(
        trigger_response
            .get("error")
            .and_then(serde_json::Value::as_str),
        Some(ProtocolError::UNAVAILABLE.name())
    );
    assert_eq!(live_server.cancel().await?, ServerExit::Cancelled);
    runtime.shutdown().await?;
    Ok(())
}
