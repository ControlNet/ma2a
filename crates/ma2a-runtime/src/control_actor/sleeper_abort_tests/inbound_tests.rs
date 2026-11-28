use std::{collections::BTreeSet, time::Duration};

use iroh::SecretKey;
use ma2a_core::{
    EndpointId, MemberCapabilities, SpaceManifestMembership, SpaceMemberV1, SpacePolicyV1,
    default_member_label,
};
use ma2a_net::CONTROL_ALPN;
use ma2a_store::{OwnedSpaceUpdate, Repository, SpaceCreation, StoreConfig};

use super::TestResult;
use crate::{
    control_actor::{
        inbound::InboundControlCompletion,
        projection_tests::{TempState, fixture},
    },
    control_sync::{ControlChanges, ControlFailure, ControlRoundTrigger},
};

#[tokio::test(start_paused = true)]
async fn no_response_inbound_completion_does_not_block_backoff_reset() -> TestResult {
    let dir = TempState::new("abort-sleeper-no-response")?;
    let (mut actor, _handle, store_task) = fixture(&StoreConfig::new(&dir.0)).await?;

    actor.maintenance.control_projection_failures = 8;
    actor.maintenance.membership_pending = Some(ControlRoundTrigger::ManifestAdvanced);
    actor.schedule_control_projection();
    assert!(!actor.maintenance.control_projections.is_empty());

    actor
        .finish_control_call(InboundControlCompletion::NoResponse)
        .await?;
    actor.refresh_after_membership_change().await?;

    assert!(actor.maintenance.control_completion.is_none());
    assert_eq!(actor.maintenance.control_projection_failures, 0);
    assert!(actor.maintenance.control_projections.is_empty());

    actor.maintenance.membership_pending = Some(ControlRoundTrigger::ManifestAdvanced);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_inbound_control_call_does_not_block_backoff_reset() -> TestResult {
    let dir = TempState::new("abort-sleeper-rejected")?;
    let config = StoreConfig::new(&dir.0);
    let (mut actor, _handle, store_task) = fixture(&config).await?;

    let peer_key = SecretKey::from_bytes(&[0x42; 32]);
    let peer_id = EndpointId::from(peer_key.public());
    let caps = MemberCapabilities::new(true, true);
    let local_member = SpaceMemberV1::new(
        actor.state.endpoint_id,
        default_member_label(actor.state.endpoint_id),
        caps,
    )?;
    let peer_member = SpaceMemberV1::new(peer_id, "peer".to_owned(), caps)?;
    let mut members = vec![local_member.clone(), peer_member];
    members.sort_by_key(SpaceMemberV1::endpoint_id);
    let mut repo = Repository::open(&config)?;
    let space_id = repo
        .create_owned_space(&SpaceCreation::new(
            10,
            local_member,
            SpacePolicyV1::phase_one_default(),
        ))?
        .space_id();
    repo.advance_owned_space(&OwnedSpaceUpdate::new(
        space_id,
        10,
        SpaceManifestMembership::new(members, Vec::new()),
    ))?;
    actor.retain_control_completion(
        ControlChanges {
            manifest: true,
            address: false,
            relay: false,
        },
        BTreeSet::new(),
    );
    actor.reconcile_control_completion().await?;

    actor.maintenance.control_projection_failures = 8;
    actor.maintenance.membership_pending = Some(ControlRoundTrigger::ManifestAdvanced);
    actor.schedule_control_projection();
    assert!(!actor.maintenance.control_projections.is_empty());

    let sender = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(peer_key)
        .relay_mode(iroh::RelayMode::Disabled)
        .clear_address_lookup()
        .bind()
        .await?;
    let conn = sender
        .connect(actor.endpoint.endpoint_addr(), CONTROL_ALPN)
        .await?;
    let (mut send, _recv) = conn.open_bi().await?;
    send.write_all(b"invalid-control-request").await?;
    send.finish()?;

    let call = tokio::time::timeout(Duration::from_secs(5), actor.control_calls.recv())
        .await?
        .ok_or("missing inbound control call")?;
    actor.handle_control_call(call).await?;
    assert!(
        actor.maintenance.control_completion.is_none(),
        "handle_control_call retained empty PendingControl before response"
    );

    let completion = tokio::time::timeout(Duration::from_secs(5), actor.control_tasks.join_next())
        .await?
        .ok_or("missing inbound control task")??;
    assert!(matches!(
        completion,
        InboundControlCompletion::Response {
            result: Err(ControlFailure::Rejected(_)),
            ..
        }
    ));
    actor.finish_control_call(completion).await?;
    actor.refresh_after_membership_change().await?;

    assert!(actor.maintenance.control_completion.is_none());
    assert_eq!(actor.maintenance.control_projection_failures, 0);
    assert!(actor.maintenance.control_projections.is_empty());

    conn.close(0_u8.into(), b"");
    sender.close().await;
    actor.finish(false).await?;
    store_task.await?;
    Ok(())
}
