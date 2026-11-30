//! The lifecycle plane has to answer exactly when the business plane cannot.
//!
//! These are the situations a caller is in when it most needs to ask whether a
//! daemon is alive: a business command is blocked in flight, or every business
//! connection slot is held by other traffic. A probe that queues behind that
//! work answers nothing, and an answer that never comes reads to the caller as
//! an absent daemon, which is how a second Runtime gets started beside a wedged first.

use std::sync::Arc;

use ma2a_core::ProtocolError;
use ma2a_store::StoreConfig;
use tokio::sync::{Semaphore, oneshot};

use crate::{
    Runtime, api,
    current_user::CurrentUserRuntime,
    ipc::{
        BUSINESS_CONNECTION_LIMIT, IpcError, IpcPaths, LIFECYCLE_DEADLINE, LocalApiClient,
        LocalApiServer,
    },
    web::{SystemClock, WebAuthConfig},
};

use super::{LiveServer, TempState, TestResult};

type RevokeGate = (oneshot::Sender<()>, oneshot::Receiver<()>);

struct ServerFixture {
    _state: TempState,
    // The Runtime has to outlive the server: dropping it stops the actor, which
    // is a different situation from the one under test.
    _runtime: Runtime,
    live: LiveServer,
    paths: IpcPaths,
    client: LocalApiClient,
    slots: Arc<Semaphore>,
    before_revoke: Arc<tokio::sync::Mutex<Option<RevokeGate>>>,
}

async fn start_server(
    name: &str,
) -> Result<ServerFixture, Box<dyn std::error::Error + Send + Sync>> {
    let state = TempState::new_named(name)?;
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
    let slots = server.business_slots();
    let before_revoke = Arc::clone(&server.mutation_hooks.before_revoke);
    Ok(ServerFixture {
        _state: state,
        _runtime: runtime,
        live: LiveServer::spawn(server),
        paths: paths.clone(),
        client: LocalApiClient::new(paths),
        slots,
        before_revoke,
    })
}

async fn spawn_blocked_revoke(
    fixture: &ServerFixture,
) -> Result<
    (
        tokio::task::JoinHandle<Result<Vec<u8>, IpcError>>,
        oneshot::Sender<()>,
    ),
    Box<dyn std::error::Error + Send + Sync>,
> {
    let (arrived, paused) = oneshot::channel();
    let (resume, gate) = oneshot::channel();
    *fixture.before_revoke.lock().await = Some((arrived, gate));
    let id = api::encode_hex(
        ma2a_core::RequestId::random()
            .map_err(|_| IpcError::InvalidFrame)?
            .as_bytes(),
    );
    let command = api::decode_command(
        format!(
            r#"{{"version":1,"operation":"space_revoke","request_id":"{id}","space_id":"{}","peer_endpoint_id":"{}"}}"#,
            "11".repeat(32),
            "22".repeat(32),
        )
        .as_bytes(),
    )?;
    let stalled = tokio::spawn({
        let client = fixture.client.clone();
        async move { client.call(&command).await }
    });
    paused.await?;
    Ok((stalled, resume))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lifecycle_call_is_answered_while_the_business_plane_is_blocked() -> TestResult {
    // Given
    let fixture = start_server("blocked-plane").await?;
    let (stalled, _resume) = spawn_blocked_revoke(&fixture).await?;

    // When
    let report = fixture.client.ping().await?;

    // Then
    assert_eq!(report.operation(), "pong");
    assert_eq!(report.api_version(), u64::from(api::LOCAL_API_VERSION));
    assert!(
        !stalled.is_finished(),
        "the business command must still be waiting"
    );
    stalled.abort();
    let _exit = fixture.live.cancel().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lifecycle_call_is_answered_when_every_business_slot_is_taken() -> TestResult {
    // Given: every business slot is held, so only the lifecycle reserve remains.
    let fixture = start_server("saturated-plane").await?;
    let held = Arc::clone(&fixture.slots)
        .acquire_many_owned(u32::try_from(BUSINESS_CONNECTION_LIMIT)?)
        .await?;
    assert_eq!(fixture.slots.available_permits(), 0);

    // When
    let answered = tokio::time::timeout(LIFECYCLE_DEADLINE, fixture.client.ping()).await?;

    // Then
    assert_eq!(answered?.operation(), "pong");
    assert!(
        matches!(
            fixture.client.probe().await,
            Err(IpcError::Api(error)) if error.code() == ProtocolError::UNAVAILABLE
        ),
        "business traffic must not consume the lifecycle reserve"
    );
    drop(held);
    let _exit = fixture.live.cancel().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lifecycle_stop_is_accepted_while_the_business_plane_is_blocked() -> TestResult {
    // Given
    let fixture = start_server("stop-while-blocked").await?;
    let (stalled, _resume) = spawn_blocked_revoke(&fixture).await?;

    // When
    let accepted = tokio::time::timeout(LIFECYCLE_DEADLINE, fixture.client.request_stop()).await?;

    // Then
    assert_eq!(accepted?.operation(), "stopping");
    let exit = tokio::time::timeout(LIFECYCLE_DEADLINE, fixture.live.exit()).await??;
    assert_eq!(exit, crate::ipc::ServerExit::ShutdownRequested);
    stalled.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_oversized_lifecycle_frame_is_rejected_at_the_ordinary_bound() -> TestResult {
    use crate::ipc::{
        framing::{FrameRef, read_reply, write_frame},
        lifecycle::{DaemonReport, LifecycleRequest},
        platform,
    };

    // Given: a live server and a valid lifecycle ping padded past MAX_LOCAL_REQUEST_BYTES.
    let fixture = start_server("oversized-lifecycle").await?;
    let mut payload = LifecycleRequest::Ping.encode();
    payload.resize(api::MAX_LOCAL_REQUEST_BYTES + 1, b' ');
    let mut stream = platform::connect(&fixture.paths).await?;

    // When
    write_frame(
        &mut stream,
        FrameRef {
            correlation: 41,
            payload: &payload,
            maximum: api::MAX_LOCAL_AGENT_REQUEST_BYTES,
        },
    )
    .await?;
    let reply = read_reply(&mut stream, api::MAX_LOCAL_RESPONSE_BYTES).await?;

    // Then: it is not answered as a lifecycle call and fails ordinary command decoding.
    assert_eq!(DaemonReport::parse(&reply.payload), None);
    let value: serde_json::Value = serde_json::from_slice(&reply.payload)?;
    assert_eq!(
        value.get("error").and_then(serde_json::Value::as_str),
        Some(ProtocolError::INVALID_INPUT.name())
    );
    let _exit = fixture.live.cancel().await?;
    Ok(())
}
