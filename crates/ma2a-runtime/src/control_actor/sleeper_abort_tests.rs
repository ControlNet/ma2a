use std::{
    collections::BTreeSet,
    error::Error,
    time::{Duration, Instant},
};

use ma2a_core::{MemberCapabilities, SpaceMemberV1, SpacePolicyV1};
use ma2a_store::{Repository, SpaceCreation, StoreConfig, StoreError};

use super::projection_tests::{TempState, fixture};
use crate::{
    RuntimeError,
    actor::{
        RuntimeHandle,
        maintenance::{ControlRoundGate, FaultPoint},
    },
    control_sync::{ControlChanges, ControlRoundOutcome, ControlRoundScope},
};

mod inbound_tests;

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

#[tokio::test(start_paused = true)]
async fn reconciliation_aborts_stale_sleeper_for_immediate_later_retry() -> TestResult {
    let dir = TempState::new("abort-sleeper-unit")?;
    let (mut actor, _handle, store_task) = fixture(&StoreConfig::new(&dir.0)).await?;

    actor.maintenance.control_projection_failures = 8;
    actor.retain_control_completion(ControlChanges::default(), BTreeSet::new());
    actor.schedule_control_projection();
    assert!(!actor.maintenance.control_projections.is_empty());

    // Reconcile through another path while the 5s backoff sleeper is still parked.
    actor.reconcile_control_completion().await?;
    assert_eq!(actor.maintenance.control_projection_failures, 0);
    assert!(
        actor.maintenance.control_projections.is_empty(),
        "stale backoff sleeper was not aborted when reconciliation succeeded"
    );

    // A later failure must now schedule an immediate retry rather than waiting 5s.
    actor.retain_control_completion(ControlChanges::default(), BTreeSet::new());
    actor.schedule_control_projection();
    tokio::time::advance(Duration::from_millis(10)).await;
    let joined = tokio::time::timeout(
        Duration::from_millis(50),
        actor.maintenance.control_projections.join_next(),
    )
    .await
    .map_err(|_| "subsequent retry was blocked behind stale 5s sleeper")?;
    assert!(joined.is_some());

    actor.finish(false).await?;
    store_task.await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn actor_loop_round_reconciliation_aborts_sleeper_so_next_failure_retries_immediately()
-> TestResult {
    let dir = TempState::new("abort-sleeper-actor")?;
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

    // Fail 7 background retries (50+100+200+400+800+1600ms) so the next sleeper waits 3.2s.
    for _ in 0..7 {
        actor
            .maintenance
            .fail_once(FaultPoint::RelayCandidateLoad, interrupted_store_error());
    }
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *actor
        .maintenance
        .control_round_gate
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ControlRoundGate {
        entered: entered_tx,
        release: release_rx,
    });
    let actor_task = tokio::spawn(actor.run());

    // Reach attempt 2 (t=0), then step through 50, 100, 200, 400, 800, 1600ms.
    wait_for_attempts(&handle, 2).await?;
    for (attempt, delay_ms) in [(3, 50), (4, 100), (5, 200), (6, 400), (7, 800), (8, 1600)] {
        tokio::time::advance(Duration::from_millis(delay_ms)).await;
        wait_for_attempts(&handle, attempt).await?;
    }
    // Now control_projections is sleeping for 3.2s. Reconcile via the gated control round.
    entered_rx.await?;
    let _ = release_tx.send(());
    wait_for_attempts(&handle, 9).await?;

    // Immediately fail a new membership refresh; it must retry right away (attempt 11)
    // instead of sitting behind the remaining ~3.2s sleeper.
    handle.fail_background_once(FaultPoint::RelayCandidateLoad, interrupted_store_error());
    let _ = handle.observe_memberships(Vec::new()).await;
    // Observe attempts: attempt 10 in observe_memberships, attempt 11 via immediate retry.
    tokio::time::advance(Duration::from_millis(50)).await;
    wait_for_attempts(&handle, 11).await?;

    handle.shutdown().await?;
    actor_task.await??;
    store_task.await?;
    Ok(())
}
