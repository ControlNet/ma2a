use std::{
    collections::BTreeSet,
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
};

use ma2a_core::{MemberCapabilities, SpaceMemberV1, SpacePolicyV1};
use ma2a_store::{Repository, SpaceCreation, StoreConfig, StoreError};

use super::projection_tests::{TempState, fixture};
use crate::{
    RuntimeError,
    actor::{
        Actor, RuntimeHandle,
        maintenance::{ControlRoundGate, FaultPoint},
    },
    control_sync::{ControlChanges, ControlRoundOutcome, ControlRoundScope, ControlRoundTrigger},
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

fn interrupted_store_error() -> RuntimeError {
    RuntimeError::from(StoreError::Io(std::io::ErrorKind::Interrupted.into()))
}

async fn wait_for_attempts(handle: &RuntimeHandle, target: usize) -> TestResult {
    let wall_deadline = Instant::now() + Duration::from_secs(5);
    while handle.candidate_refresh_attempts() < target {
        if Instant::now() >= wall_deadline {
            return Err(format!(
                "timed out waiting for {target} attempts (observed {})",
                handle.candidate_refresh_attempts()
            )
            .into());
        }
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = handle.status().await?;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    Ok(())
}

async fn setup_actor_with_pending_projection(
    label: &str,
) -> TestResult<(
    TempState,
    Actor,
    RuntimeHandle,
    tokio::task::JoinHandle<()>,
    tokio::sync::oneshot::Sender<()>,
)> {
    let dir = TempState::new(label)?;
    let config = StoreConfig::new(&dir.0);
    let (mut actor, handle, store_task) = fixture(&config).await?;
    let member = SpaceMemberV1::new(
        actor.state.endpoint_id,
        "owner".to_owned(),
        MemberCapabilities::new(true, true),
    )?;
    let created = Repository::open(&config)?.create_owned_space(&SpaceCreation::new(
        10,
        member,
        SpacePolicyV1::phase_one_default(),
    ))?;
    let scheduled = actor
        .control_queue
        .request(ControlRoundScope::all(), None)
        .ok_or("no control round")?;
    actor
        .maintenance
        .fail_once(FaultPoint::RelayCandidateLoad, interrupted_store_error());
    let outcome = ControlRoundOutcome {
        revision: Some(created.revision()),
        dialed_peers: BTreeSet::new(),
        synchronized_peers: BTreeSet::new(),
        changes: ControlChanges {
            manifest: true,
            address: false,
            relay: false,
        },
        incomplete: false,
    };
    actor
        .finish_control_round(Ok((scheduled, Ok(Some(outcome)))))
        .await?;
    assert_eq!(handle.candidate_refresh_attempts(), 1);

    let (entered_tx, _entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *actor
        .maintenance
        .control_round_gate
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ControlRoundGate {
        entered: entered_tx,
        release: release_rx,
    });
    Ok((dir, actor, handle, store_task, release_tx))
}

#[tokio::test(start_paused = true)]
async fn consecutive_projection_failures_back_off_and_reset_on_recovery() -> TestResult {
    let (_dir, actor, handle, store_task, release_tx) =
        setup_actor_with_pending_projection("backoff").await?;
    for _ in 0..5 {
        actor
            .maintenance
            .fail_once(FaultPoint::RelayCandidateLoad, interrupted_store_error());
    }
    let events = Arc::clone(&actor.control_schedule_events);
    let actor_task = tokio::spawn(actor.run());

    // First background retry (attempt 2) runs immediately at t = 0 and fails.
    wait_for_attempts(&handle, 2).await?;
    tokio::time::advance(Duration::from_millis(40)).await;
    let _ = handle.status().await?;
    assert_eq!(
        handle.candidate_refresh_attempts(),
        2,
        "second retry must wait for 50ms backoff instead of spinning at t = 0"
    );

    // Subsequent retries double: 50ms, 100ms, 200ms, 400ms, 800ms.
    for (expected_attempt, delay_ms) in [(3, 50), (4, 100), (5, 200), (6, 400), (7, 800)] {
        if expected_attempt > 3 {
            tokio::time::advance(Duration::from_millis(delay_ms - 10)).await;
            let _ = handle.status().await?;
            assert_eq!(
                handle.candidate_refresh_attempts(),
                expected_attempt - 1,
                "attempt {expected_attempt} fired before {delay_ms}ms backoff elapsed"
            );
        }
        tokio::time::advance(Duration::from_millis(10)).await;
        wait_for_attempts(&handle, expected_attempt).await?;
    }

    assert!(
        events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&ControlRoundTrigger::ManifestAdvanced)
    );
    assert_eq!(
        super::completion::control_projection_retry_delay(0),
        Duration::ZERO
    );
    assert_eq!(
        super::completion::control_projection_retry_delay(1),
        Duration::from_millis(50)
    );
    assert_eq!(
        super::completion::control_projection_retry_delay(8),
        Duration::from_secs(5)
    );
    assert_eq!(
        super::completion::control_projection_retry_delay(u32::MAX),
        Duration::from_secs(5)
    );

    let _ = release_tx.send(());
    handle.shutdown().await?;
    actor_task.await??;
    store_task.await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn sustained_projection_failures_do_not_starve_periodic_maintenance() -> TestResult {
    let (_dir, actor, handle, store_task, release_tx) =
        setup_actor_with_pending_projection("no-starve").await?;
    let period = super::control_period(actor.state.endpoint_id);
    for _ in 0..40 {
        actor
            .maintenance
            .fail_once(FaultPoint::RelayCandidateLoad, interrupted_store_error());
    }
    let events = Arc::clone(&actor.control_schedule_events);
    let actor_task = tokio::spawn(actor.run());

    wait_for_attempts(&handle, 2).await?;
    for _ in 0..period.as_secs() + 2 {
        tokio::time::advance(Duration::from_secs(1)).await;
        let _ = handle.status().await?;
    }
    let periodic_fired = events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&ControlRoundTrigger::Periodic);
    let attempts = handle.candidate_refresh_attempts();

    let _ = release_tx.send(());
    handle.shutdown().await?;
    actor_task.await??;
    store_task.await?;

    assert!(
        periodic_fired,
        "periodic maintenance was starved during sustained projection failures"
    );
    assert!(
        attempts < 35,
        "projection retries were not bounded by backoff over {period:?} (attempts={attempts})"
    );
    Ok(())
}

#[tokio::test]
async fn successful_reconciliation_resets_projection_backoff_counter() -> TestResult {
    let dir = TempState::new("reset-counter")?;
    let (mut actor, _handle, store_task) = fixture(&StoreConfig::new(&dir.0)).await?;
    actor.maintenance.control_projection_failures = 5;
    actor.retain_control_completion(ControlChanges::default(), BTreeSet::new());
    actor.reconcile_control_completion().await?;
    assert_eq!(actor.maintenance.control_projection_failures, 0);
    actor.finish(false).await?;
    store_task.await?;
    Ok(())
}
