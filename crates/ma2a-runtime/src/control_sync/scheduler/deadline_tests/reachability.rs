use std::sync::Arc;

use ma2a_core::EndpointId;
use tokio::sync::oneshot;

use super::fixture::{Fixture, TestResult, setup_fixture};
use crate::{
    RuntimeError,
    control_sync::{ControlRoundRequest, ControlRoundRunner, ControlRoundScope},
};

async fn run_targeted_waiter(
    f: &mut Fixture,
    peer: EndpointId,
    dial_succeeds: bool,
) -> TestResult<RuntimeError> {
    let (reply, waiter) = oneshot::channel();
    let targeted = f
        .actor
        .control_queue
        .request(ControlRoundScope::peer(peer), Some(reply))
        .ok_or("missing targeted round")?;
    let outcome = ControlRoundRunner::new(
        f.actor.store.clone(),
        f.actor.endpoint.control_client(),
        Arc::clone(&f.actor.clock),
    )
    .run_with_dialer(
        ControlRoundRequest {
            local_endpoint_id: f.actor.state.endpoint_id,
            rotation: targeted.rotation(),
            now_ms: 10_000,
            scope: targeted.scope().clone(),
        },
        move |_, _| async move {
            if dial_succeeds {
                Ok(Vec::new())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "unreachable",
                ))
            }
        },
    )
    .await;
    f.actor
        .finish_control_round(Ok((targeted, outcome)))
        .await?;
    Ok(waiter
        .await?
        .expect_err("failed targeted waiter must return error"))
}

#[tokio::test(start_paused = true)]
async fn round_with_reachable_and_unreachable_peers_completes_and_reports_each_peer() -> TestResult
{
    let mut f = setup_fixture("mixed-reachability", 0x5d).await?;
    let peer_b_id = f.peer_b_id;
    let undialed_peer = ma2a_net::EndpointSecret::parse(&[0x5f; 32])?.endpoint_id();

    let unreachable_err = run_targeted_waiter(&mut f, peer_b_id, false).await?;
    assert!(!unreachable_err.is_control_not_dialed());

    let undialed_err = run_targeted_waiter(&mut f, undialed_peer, true).await?;
    assert!(undialed_err.is_control_not_dialed());

    let (global_reply, global_waiter) = oneshot::channel();
    let global = f
        .actor
        .control_queue
        .request(ControlRoundScope::all(), Some(global_reply))
        .ok_or("missing global round")?;
    let owner_id = f.owner_id;
    let gen2_response = f.gen2_response.clone();
    let outcome = ControlRoundRunner::new(
        f.actor.store.clone(),
        f.actor.endpoint.control_client(),
        Arc::clone(&f.actor.clock),
    )
    .run_with_dialer(
        ControlRoundRequest {
            local_endpoint_id: f.actor.state.endpoint_id,
            rotation: global.rotation(),
            now_ms: 10_000,
            scope: global.scope().clone(),
        },
        move |peer, _| {
            let response = gen2_response.clone();
            async move {
                if peer == owner_id {
                    Ok::<Vec<u8>, std::io::Error>(response)
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        "unreachable",
                    ))
                }
            }
        },
    )
    .await;

    let round_outcome = outcome
        .as_ref()
        .ok()
        .and_then(|inner| inner.as_ref())
        .ok_or("expected round outcome")?;
    assert!(!round_outcome.incomplete);
    assert_eq!(round_outcome.synchronized_peers, [f.owner_id].into());
    assert_eq!(round_outcome.dialed_peers, [f.owner_id, f.peer_b_id].into());

    f.actor.finish_control_round(Ok((global, outcome))).await?;
    f.actor.reconcile_control_completion().await?;
    assert!(global_waiter.await?.is_ok());
    assert!(f.actor.synchronized_control_peers.contains(&f.owner_id));
    assert!(!f.actor.synchronized_control_peers.contains(&f.peer_b_id));

    f.actor.finish(false).await?;
    f.store_task.await?;
    Ok(())
}
