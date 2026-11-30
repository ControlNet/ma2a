//! Remote `start` and `starting` recovery honor authorization withdrawal and unavailability.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use ma2a_core::service::{ProcessReason, ProcessReply, ProcessState, ServiceError};
use ma2a_services::{
    client::{ClientError, hosted},
    supervisor::{SupervisorRequest, SupervisorStatus, status},
};
use ma2a_store::{ProcessCreation, ProcessTransition};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use super::{Harness, TestResult, pipe, reaches, request_id, start, started};
use crate::{
    clock::SystemClock,
    processes::{ProcessHosting, ProcessManager, serve},
    store::{ServiceStoreCommand, StoreClient, StoreCommand},
};

/// Wraps `store` with a forwarder that holds ONLY the first Store command (the startup scan)
/// until `release` is notified, forwarding every subsequent command immediately.
fn gated_scan_store(
    store: &StoreClient,
) -> (StoreClient, Arc<Notify>, Arc<Notify>, Arc<AtomicUsize>) {
    let (store_tx, mut store_rx) = mpsc::channel(crate::store::STORE_CAPACITY);
    let real_store = store.sender.clone();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let other_count = Arc::new(AtomicUsize::new(0));
    let entered_tx = Arc::clone(&entered);
    let release_rx = Arc::clone(&release);
    let count = Arc::clone(&other_count);
    tokio::spawn(async move {
        let mut paused_once = false;
        while let Some(command) = store_rx.recv().await {
            if !paused_once {
                paused_once = true;
                let entered_tx = Arc::clone(&entered_tx);
                let release_rx = Arc::clone(&release_rx);
                let real_store = real_store.clone();
                tokio::spawn(async move {
                    entered_tx.notify_one();
                    release_rx.notified().await;
                    let _sent = real_store.send(command).await;
                });
                continue;
            }
            count.fetch_add(1, Ordering::AcqRel);
            if real_store.send(command).await.is_err() {
                break;
            }
        }
    });
    (StoreClient::new(store_tx), entered, release, other_count)
}

/// Wraps `store` so the first `ServiceStoreCommand::Authorize` pauses until `release` is
/// notified, while every other Store command proceeds immediately.
fn gated_authorize_store(store: &StoreClient) -> (StoreClient, Arc<Notify>, Arc<Notify>) {
    let (store_tx, mut store_rx) = mpsc::channel(crate::store::STORE_CAPACITY);
    let real_store = store.sender.clone();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let entered_tx = Arc::clone(&entered);
    let release_rx = Arc::clone(&release);
    tokio::spawn(async move {
        let mut paused_once = false;
        while let Some(command) = store_rx.recv().await {
            if !paused_once
                && matches!(
                    command,
                    StoreCommand::Services(ServiceStoreCommand::Authorize { .. })
                )
            {
                paused_once = true;
                let entered_tx = Arc::clone(&entered_tx);
                let release_rx = Arc::clone(&release_rx);
                let real_store = real_store.clone();
                tokio::spawn(async move {
                    entered_tx.notify_one();
                    release_rx.notified().await;
                    let _sent = real_store.send(command).await;
                });
                continue;
            }
            if real_store.send(command).await.is_err() {
                break;
            }
        }
    });
    (StoreClient::new(store_tx), entered, release)
}

/// Wraps `store` so the next `fail_count` `ServiceStoreCommand::Authorize` calls drop silently
/// (producing `ServiceError::Unavailable`), while every other Store command proceeds normally.
fn failing_authorize_store(
    store: &StoreClient,
    fail_count: usize,
) -> (StoreClient, Arc<AtomicUsize>) {
    let (store_tx, mut store_rx) = mpsc::channel(crate::store::STORE_CAPACITY);
    let real_store = store.sender.clone();
    let remaining = Arc::new(AtomicUsize::new(fail_count));
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_tx = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Some(command) = store_rx.recv().await {
            if matches!(
                command,
                StoreCommand::Services(ServiceStoreCommand::Authorize { .. })
            ) {
                seen_tx.fetch_add(1, Ordering::AcqRel);
                if remaining
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                    .is_ok()
                {
                    drop(command);
                    continue;
                }
            }
            if real_store.send(command).await.is_err() {
                break;
            }
        }
    });
    (StoreClient::new(store_tx), seen)
}

struct GatedScan {
    manager: ProcessManager,
    shutdown: CancellationToken,
    release_scan: Arc<Notify>,
    reconcile_task: tokio::task::JoinHandle<()>,
}

async fn start_gated_scan(harness: &Harness) -> GatedScan {
    let (gated_store, scan_entered, release_scan, _) = gated_scan_store(&harness.store);
    let shutdown = CancellationToken::new();
    let manager = ProcessManager::new(
        (harness.local, gated_store, Arc::new(SystemClock)),
        (&harness.state.0, Some(ProcessHosting::in_process())),
        shutdown.clone(),
    );
    manager.fence_startup();
    let reconcile_task = tokio::spawn({
        let manager = manager.clone();
        async move { manager.reconcile().await }
    });
    scan_entered.notified().await;
    GatedScan {
        manager,
        shutdown,
        release_scan,
        reconcile_task,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_start_waiting_on_startup_scan_honors_cancel_token() -> TestResult {
    let harness = Harness::new("c05-scan-cancel").await?;
    let gated = start_gated_scan(&harness).await;

    let marker = harness.state.0.join("child-scan-cancel");
    let start_spec = start(&format!("touch {}; sleep 1", marker.display()))?;
    let req = request_id(110)?;
    let ((mut reader, _writer), (mut host_reader, mut host_writer)) = pipe();
    let stop = CancellationToken::new();
    let host = tokio::spawn({
        let manager = gated.manager.clone();
        let stop = stop.clone();
        let creator = harness.creator;
        async move {
            let scope = (
                (creator, req),
                ma2a_core::service::ProcessRequest::Start(start_spec),
                &stop,
            );
            serve(&manager, scope, (&mut host_reader, &mut host_writer)).await
        }
    });
    let caller = tokio::spawn(async move { hosted::call(&mut reader).await });

    tokio::time::sleep(Duration::from_millis(80)).await;
    harness.withdraw_creator().await?;
    stop.cancel();

    let answer = tokio::time::timeout(Duration::from_millis(500), caller)
        .await
        .map_err(|_| "remote Start ignored cancel token while waiting on startup scan")??;
    let _report = tokio::time::timeout(Duration::from_millis(500), host).await??;
    assert!(matches!(
        answer,
        Err(ClientError::Rejected(
            ServiceError::Unavailable | ServiceError::Unauthorized
        ))
    ));
    let row = harness
        .store
        .processes(move |repo| repo.process_by_binding(harness.creator, req))
        .await??;
    assert!(row.is_none(), "no Process row may be created: {row:?}");

    gated.release_scan.notify_one();
    gated.reconcile_task.await?;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!marker.exists(), "withdrawn start launched a child");
    gated.shutdown.cancel();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_start_waiting_on_startup_scan_rechecks_auth_before_create() -> TestResult {
    let harness = Harness::new("c05-scan-recheck").await?;
    let gated = start_gated_scan(&harness).await;

    let marker = harness.state.0.join("child-scan-recheck");
    let start_spec = start(&format!("touch {}; sleep 1", marker.display()))?;
    let req = request_id(111)?;
    let ((mut reader, _writer), (mut host_reader, mut host_writer)) = pipe();
    let stop = CancellationToken::new();
    let host = tokio::spawn({
        let manager = gated.manager.clone();
        let stop = stop.clone();
        let creator = harness.creator;
        async move {
            let scope = (
                (creator, req),
                ma2a_core::service::ProcessRequest::Start(start_spec),
                &stop,
            );
            serve(&manager, scope, (&mut host_reader, &mut host_writer)).await
        }
    });
    let caller = tokio::spawn(async move { hosted::call(&mut reader).await });

    // Withdraw grant before the periodic watcher cancels `stop`, then release the scan.
    tokio::time::sleep(Duration::from_millis(80)).await;
    harness.withdraw_creator().await?;
    gated.release_scan.notify_one();
    gated.reconcile_task.await?;

    let answer = tokio::time::timeout(Duration::from_secs(2), caller).await??;
    let _report = tokio::time::timeout(Duration::from_secs(2), host).await??;
    assert!(matches!(
        answer,
        Err(ClientError::Rejected(ServiceError::Unauthorized))
    ));
    let row = harness
        .store
        .processes(move |repo| repo.process_by_binding(harness.creator, req))
        .await??;
    assert!(row.is_none(), "no Process row may be created: {row:?}");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!marker.exists(), "withdrawn start launched a child");
    gated.shutdown.cancel();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disconnected_authorized_remote_start_runs_after_startup_scan() -> TestResult {
    let harness = Harness::new("c05-scan-disconnect").await?;
    let gated = start_gated_scan(&harness).await;

    let marker = harness.state.0.join("child-scan-disconnect");
    let start_spec = start(&format!("touch {}; exit 0", marker.display()))?;
    let req = request_id(116)?;
    let (caller, (mut host_reader, mut host_writer)) = pipe();
    let stop = CancellationToken::new();
    let host = tokio::spawn({
        let manager = gated.manager.clone();
        let creator = harness.creator;
        async move {
            let scope = (
                (creator, req),
                ma2a_core::service::ProcessRequest::Start(start_spec),
                &stop,
            );
            serve(&manager, scope, (&mut host_reader, &mut host_writer)).await
        }
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    drop(caller);
    gated.release_scan.notify_one();
    gated.reconcile_task.await?;

    let _report = tokio::time::timeout(Duration::from_secs(5), host).await??;
    let row = harness
        .store
        .processes(move |repo| repo.process_by_binding(harness.creator, req))
        .await??
        .ok_or("disconnected authorized start should still create a Process")?;
    reaches(&gated.manager, row.id, ProcessState::Exited).await?;
    assert!(
        marker.exists(),
        "authorized start should run after caller disconnect"
    );
    gated.shutdown.cancel();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_start_withdrawn_before_go_aborts_without_starting_child() -> TestResult {
    let harness = Harness::new("c05-before-go").await?;
    let (gated_store, auth_entered, release_auth) = gated_authorize_store(&harness.store);
    let shutdown = CancellationToken::new();
    let manager = ProcessManager::new(
        (harness.local, gated_store, Arc::new(SystemClock)),
        (&harness.state.0, Some(ProcessHosting::in_process())),
        shutdown.clone(),
    );

    let marker = harness.state.0.join("child-before-go");
    let start_spec = start(&format!("touch {}; sleep 1", marker.display()))?;
    let req = request_id(112)?;
    let ((mut reader, _writer), (mut host_reader, mut host_writer)) = pipe();
    let stop = CancellationToken::new();
    let host = tokio::spawn({
        let manager = manager.clone();
        let creator = harness.creator;
        async move {
            let scope = (
                (creator, req),
                ma2a_core::service::ProcessRequest::Start(start_spec),
                &stop,
            );
            serve(&manager, scope, (&mut host_reader, &mut host_writer)).await
        }
    });
    let caller = tokio::spawn(async move { hosted::call(&mut reader).await });

    // Wait until Starting is committed and the pre-Go authorization check is reached, then withdraw.
    tokio::time::timeout(Duration::from_secs(5), auth_entered.notified()).await?;
    harness.withdraw_creator().await?;
    release_auth.notify_one();

    let (_accept, reply) = tokio::time::timeout(Duration::from_secs(5), caller).await???;
    let _report = tokio::time::timeout(Duration::from_secs(5), host).await??;
    let ProcessReply::Summary(summary) = reply else {
        return Err(format!("expected Summary reply, got {reply:?}").into());
    };
    assert_eq!(summary.state, ProcessState::Failed);
    assert_eq!(summary.reason, Some(ProcessReason::Interrupted));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !marker.exists(),
        "child must never start after pre-Go withdrawal"
    );
    let recorded = status::read(&manager.directory(summary.id))?;
    assert!(
        matches!(recorded, Some(SupervisorStatus::NeverStarted(_))),
        "expected NeverStarted supervisor status, got {recorded:?}"
    );
    shutdown.cancel();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumed_starting_row_with_withdrawn_grant_aborts_without_go_on_restart() -> TestResult {
    // Given: a prior boot left a Starting row whose supervisor is still awaiting Go.
    let harness = Harness::new("c05-restart-starting").await?;
    let (prior_manager, prior_shutdown) = harness.manager();
    let marker = harness.state.0.join("child-restart-starting");
    let start_spec = start(&format!("touch {}; sleep 1", marker.display()))?;
    let (creation, credentials) = prior_manager
        .create((harness.creator, request_id(113)?), &start_spec)
        .await?;
    let ProcessCreation::Created(created) = creation else {
        return Err("expected Created row".into());
    };
    let _proven = prior_manager.launch(credentials, start_spec).await?;
    harness
        .store
        .processes(move |repo| {
            repo.transition_process(
                created.id,
                ProcessTransition {
                    to: ProcessState::Starting,
                    reason: None,
                    termination: None,
                    at_ms: 10,
                },
            )
        })
        .await??;
    prior_shutdown.cancel();

    // When: grant is withdrawn and the new Runtime runs startup recovery (without converge).
    harness.withdraw_creator().await?;
    let (second, second_shutdown) = harness.manager();
    second.reconcile().await;

    // Then: the follower settles Starting to Failed(Interrupted) without ever sending Go.
    let failed = reaches(&second, created.id, ProcessState::Failed).await?;
    assert_eq!(failed.reason, Some(ProcessReason::Interrupted));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !marker.exists(),
        "resumed Starting row started child despite withdrawn grant"
    );
    let recorded = status::read(&second.directory(created.id))?;
    assert!(
        matches!(recorded, Some(SupervisorStatus::NeverStarted(_))),
        "expected NeverStarted supervisor status, got {recorded:?}"
    );
    second_shutdown.cancel();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumed_starting_row_withdrawn_before_go_aborts_without_child() -> TestResult {
    let harness = Harness::new("c05-restart-gate").await?;
    let (prior_manager, prior_shutdown) = harness.manager();
    let marker = harness.state.0.join("child-restart-gate");
    let start_spec = start(&format!("touch {}; sleep 1", marker.display()))?;
    let (creation, credentials) = prior_manager
        .create((harness.creator, request_id(114)?), &start_spec)
        .await?;
    let ProcessCreation::Created(created) = creation else {
        return Err("expected Created row".into());
    };
    let _proven = prior_manager.launch(credentials, start_spec).await?;
    harness
        .store
        .processes(move |repo| {
            repo.transition_process(
                created.id,
                ProcessTransition {
                    to: ProcessState::Starting,
                    reason: None,
                    termination: None,
                    at_ms: 10,
                },
            )
        })
        .await??;
    prior_shutdown.cancel();

    let (gated_store, auth_entered, release_auth) = gated_authorize_store(&harness.store);
    let second_shutdown = CancellationToken::new();
    let second = ProcessManager::new(
        (harness.local, gated_store, Arc::new(SystemClock)),
        (&harness.state.0, Some(ProcessHosting::in_process())),
        second_shutdown.clone(),
    );
    second.reconcile().await;

    tokio::time::timeout(Duration::from_secs(5), auth_entered.notified()).await?;
    harness.withdraw_creator().await?;
    release_auth.notify_one();

    let failed = reaches(&second, created.id, ProcessState::Failed).await?;
    assert_eq!(failed.reason, Some(ProcessReason::Interrupted));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !marker.exists(),
        "resumed Starting row started child after pre-Go withdrawal"
    );
    second_shutdown.cancel();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumed_starting_row_still_authorized_starts_on_recovery() -> TestResult {
    let harness = Harness::new("c07-restart-auth-ok").await?;
    let (prior_manager, prior_shutdown) = harness.manager();
    let marker = harness.state.0.join("child-c07-restart-ok");
    let start_spec = start(&format!("touch {}; exit 0", marker.display()))?;
    let (creation, credentials) = prior_manager
        .create((harness.creator, request_id(119)?), &start_spec)
        .await?;
    let ProcessCreation::Created(created) = creation else {
        return Err("expected Created row".into());
    };
    let _proven = prior_manager.launch(credentials, start_spec).await?;
    harness
        .store
        .processes(move |repo| {
            repo.transition_process(
                created.id,
                ProcessTransition {
                    to: ProcessState::Starting,
                    reason: None,
                    termination: None,
                    at_ms: 10,
                },
            )
        })
        .await??;
    prior_shutdown.cancel();

    let (gated_store, auth_entered, release_auth) = gated_authorize_store(&harness.store);
    let second_shutdown = CancellationToken::new();
    let second = ProcessManager::new(
        (harness.local, gated_store, Arc::new(SystemClock)),
        (&harness.state.0, Some(ProcessHosting::in_process())),
        second_shutdown.clone(),
    );
    second.reconcile().await;

    // An unrelated Store revision bump while Go is pending must not abort a still-authorized start.
    tokio::time::timeout(Duration::from_secs(5), auth_entered.notified()).await?;
    harness.store.advance_revision().await?;
    release_auth.notify_one();

    reaches(&second, created.id, ProcessState::Exited).await?;
    assert!(
        marker.exists(),
        "still-authorized resumed Starting row should start and run child"
    );
    second_shutdown.cancel();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumed_starting_row_already_active_with_withdrawn_grant_terminates_on_restart()
-> TestResult {
    let harness = Harness::new("c05-restart-active").await?;
    let (prior_manager, prior_shutdown) = harness.manager();
    let marker = harness.state.0.join("child-restart-active");
    let start_spec = start(&format!("touch {}; sleep 5", marker.display()))?;
    let (creation, credentials) = prior_manager
        .create((harness.creator, request_id(126)?), &start_spec)
        .await?;
    let ProcessCreation::Created(created) = creation else {
        return Err("expected Created row".into());
    };
    let _watch = prior_manager.launch(credentials, start_spec).await?;
    harness
        .store
        .processes(move |repo| {
            repo.transition_process(
                created.id,
                ProcessTransition {
                    to: ProcessState::Starting,
                    reason: None,
                    termination: None,
                    at_ms: 10,
                },
            )
        })
        .await??;
    let go_channel = prior_manager
        .address(created.id)
        .connect(&credentials)
        .await?;
    let reported = crate::processes::follow::request(go_channel, SupervisorRequest::Go).await?;
    assert!(matches!(reported, SupervisorStatus::Running(_, _)));
    prior_shutdown.cancel();

    harness.withdraw_creator().await?;
    let (second, second_shutdown) = harness.manager();
    second.reconcile().await;

    let ended = reaches(&second, created.id, ProcessState::Terminated).await?;
    assert_eq!(ended.reason, Some(ProcessReason::Unauthorized));
    second_shutdown.cancel();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unavailable_auth_check_before_go_retries_without_sending_go() -> TestResult {
    // Given: Store `Authorize` fails twice transiently (Unavailable) before succeeding, while
    // authorization is withdrawn after the first failure so the eventual retry must NOT launch.
    let harness = Harness::new("c05-auth-unavail").await?;
    let (flaky_store, seen) = failing_authorize_store(&harness.store, 2);
    let shutdown = CancellationToken::new();
    let manager = ProcessManager::new(
        (harness.local, flaky_store, Arc::new(SystemClock)),
        (&harness.state.0, Some(ProcessHosting::in_process())),
        shutdown.clone(),
    );

    let marker = harness.state.0.join("child-unavail");
    let start_spec = start(&format!("touch {}; sleep 1", marker.display()))?;
    let (creation, credentials) = manager
        .create((harness.creator, request_id(115)?), &start_spec)
        .await?;
    let ProcessCreation::Created(created) = creation else {
        return Err("expected Created row".into());
    };
    let _record = manager.bring_up(credentials, start_spec).await?;

    // Wait until at least one Authorize check ran and failed transiently, and withdraw grant
    // before the follower's retry succeeds.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while seen.load(Ordering::Acquire) < 1 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !marker.exists(),
        "Go was sent while authorization check was unavailable"
    );
    harness.withdraw_creator().await?;

    let failed = reaches(&manager, created.id, ProcessState::Failed).await?;
    assert_eq!(failed.reason, Some(ProcessReason::Interrupted));
    assert!(seen.load(Ordering::Acquire) >= 3);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!marker.exists(), "child ran after retry");
    shutdown.cancel();
    Ok(())
}

#[test]
fn start_abort_error_maps_supervisor_and_cancelled_errors_to_unavailable() {
    use crate::processes::start::start_abort_error;

    for raw in [
        ServiceError::Unreachable,
        ServiceError::Unauthorized,
        ServiceError::Cancelled,
        ServiceError::Unavailable,
    ] {
        assert_eq!(start_abort_error(raw), ServiceError::Unavailable);
    }
    assert_eq!(
        start_abort_error(ServiceError::UnknownProcess),
        ServiceError::UnknownProcess
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn running_remote_process_is_stopped_by_maintenance_loop_after_grant_withdrawal() -> TestResult
{
    let harness = Harness::new("maintain-withdraw").await?;
    let (manager, shutdown) = harness.manager();
    manager.fence_startup();
    let maintain = tokio::spawn(crate::processes::run(manager.clone()));

    let record = started(&harness, &manager, (131, "trap '' TERM; sleep 60")).await?;
    reaches(&manager, record.id, ProcessState::Running).await?;

    let withdrawn_at = tokio::time::Instant::now();
    harness.withdraw_creator().await?;

    let ended = tokio::time::timeout(
        Duration::from_secs(10),
        reaches(&manager, record.id, ProcessState::Terminated),
    )
    .await
    .map_err(|_| "maintenance loop did not stop unauthorized Process within 10 s")??;
    let elapsed = withdrawn_at.elapsed();
    assert_eq!(ended.reason, Some(ProcessReason::Unauthorized));
    assert!(
        elapsed < Duration::from_secs(10),
        "withdrawal took {elapsed:?}, expected < 10 s"
    );

    shutdown.cancel();
    maintain.await?;
    Ok(())
}

fn downgrade_process_db_to_v15(
    db_path: &std::path::Path,
    process_id: ma2a_core::service::ProcessId,
) -> TestResult {
    let connection = rusqlite::Connection::open(db_path)?;
    connection.execute_batch(
        "ALTER TABLE processes
             ADD COLUMN starting_abort INTEGER CHECK (starting_abort IS NULL OR starting_abort IN (0, 1));
         DELETE FROM schema_migrations WHERE version = 16;
         PRAGMA user_version = 15;",
    )?;
    connection.execute(
        "UPDATE processes SET starting_abort = 0 WHERE process_id = ?1",
        [process_id.as_bytes().as_slice()],
    )?;
    Ok(())
}

async fn seed_v15_unauthorized_starting_db(
    state: &super::TempState,
    marker: &std::path::Path,
) -> TestResult<(ma2a_core::EndpointId, ma2a_core::service::ProcessId)> {
    let config = ma2a_store::StoreConfig::new(&state.0);
    let backend = crate::store::StoreBackend::open(&config)?;
    let (sender, receiver) = mpsc::channel(crate::store::STORE_CAPACITY);
    let store_task = tokio::task::spawn_blocking(move || backend.run(receiver));
    let store = StoreClient::new(sender);
    let local = store.initialize().await?.endpoint_id;
    let creator: ma2a_core::EndpointId = iroh::SecretKey::generate().public().into();
    let owner = ma2a_core::SpaceMemberV1::new(
        local,
        "owner".to_owned(),
        ma2a_core::MemberCapabilities::new(true, false),
    )?;
    let peer = ma2a_core::SpaceMemberV1::new(
        creator,
        "creator".to_owned(),
        ma2a_core::MemberCapabilities::new(true, false),
    )?;
    let space = store
        .create_owned_space(ma2a_store::SpaceCreation::new(
            1_000,
            owner.clone(),
            ma2a_core::SpacePolicyV1::phase_one_default(),
        ))
        .await?
        .space_id();
    store
        .processes(move |repo| -> Result<(), ma2a_store::StoreError> {
            let mut members = vec![owner, peer];
            members.sort_by_key(ma2a_core::SpaceMemberV1::endpoint_id);
            repo.advance_owned_space(&ma2a_store::OwnedSpaceUpdate::new(
                space,
                2_000,
                ma2a_core::SpaceManifestMembership::new(members, Vec::new()),
            ))?;
            repo.expose_service(space, &ma2a_store::LocalExposure::Process)?;
            Ok(())
        })
        .await??;
    store
        .grant_owned_space_member(crate::store::OwnedMemberGrant {
            space_id: space,
            endpoint_id: creator,
            services: [true; 8],
            issued_at_ms: 3_000,
            local_endpoint_id: local,
        })
        .await?
        .map_err(|refusal| format!("{refusal:?}"))?;

    let shutdown = CancellationToken::new();
    let manager = ProcessManager::new(
        (local, store.clone(), Arc::new(SystemClock)),
        (&state.0, Some(ProcessHosting::in_process())),
        shutdown.clone(),
    );
    let start_spec = start(&format!("touch {}; sleep 1", marker.display()))?;
    let (creation, credentials) = manager
        .create((creator, request_id(132)?), &start_spec)
        .await?;
    let ProcessCreation::Created(created) = creation else {
        return Err("expected Created row".into());
    };
    let _proven = manager.launch(credentials, start_spec).await?;
    store
        .processes(move |repo| {
            repo.transition_process(
                created.id,
                ProcessTransition {
                    to: ProcessState::Starting,
                    reason: None,
                    termination: None,
                    at_ms: 10,
                },
            )
        })
        .await??;
    store
        .grant_owned_space_member(crate::store::OwnedMemberGrant {
            space_id: space,
            endpoint_id: creator,
            services: [false; 8],
            issued_at_ms: 4_000,
            local_endpoint_id: local,
        })
        .await?
        .map_err(|refusal| format!("{refusal:?}"))?;
    shutdown.cancel();
    drop((manager, store));
    store_task.await?;
    downgrade_process_db_to_v15(&config.database_path(), created.id)?;
    Ok((local, created.id))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn previous_schema_v15_database_opens_and_recovers_unauthorized_process() -> TestResult {
    let state = super::TempState::new("v15-recover")?;
    let marker = state.0.join("child-v15-recover");
    let (local, process_id) = seed_v15_unauthorized_starting_db(&state, &marker).await?;

    let backend = crate::store::StoreBackend::open(&ma2a_store::StoreConfig::new(&state.0))?;
    let (sender, receiver) = mpsc::channel(crate::store::STORE_CAPACITY);
    let store_task = tokio::task::spawn_blocking(move || backend.run(receiver));
    let store = StoreClient::new(sender);
    let _identity = store.initialize().await?;
    let shutdown = CancellationToken::new();
    let recovered = ProcessManager::new(
        (local, store.clone(), Arc::new(SystemClock)),
        (&state.0, Some(ProcessHosting::in_process())),
        shutdown.clone(),
    );
    recovered.fence_startup();
    let maintain = tokio::spawn(crate::processes::run(recovered.clone()));

    let failed = reaches(&recovered, process_id, ProcessState::Failed).await?;
    assert_eq!(failed.reason, Some(ProcessReason::Interrupted));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!marker.exists(), "unauthorized v15 Process started child");

    shutdown.cancel();
    maintain.await?;
    drop(recovered);
    drop(store);
    store_task.await?;
    Ok(())
}
