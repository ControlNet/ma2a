mod fixture;

use std::{sync::atomic::Ordering, time::Duration};

use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey, endpoint::presets};
use ma2a_core::{
    AddressEndpointDataV1, AddressRecordScope, AddressRecordValidity, ControlArtifactKind,
    ControlArtifactV1, ControlCursorV1, ControlPageV1, ControlRequestV1, EndpointId,
    SpaceAddressRecordV1, SpaceId,
};
use ma2a_net::CONTROL_ALPN;
use ma2a_store::StoreError;

use crate::{
    RuntimeError, actor::maintenance::FaultPoint, error::RuntimeErrorKind, store::StoreClient,
};
use fixture::{NOW_MS, TestResult, setup_three_peer_fixture};

async fn build_route_push(
    (store, space_id): (&StoreClient, SpaceId),
    (peer_key, data): (&SecretKey, AddressEndpointDataV1),
) -> TestResult<Vec<u8>> {
    let chain = store.load_space_chain(space_id).await?.ok_or("no chain")?;
    let cursor = ControlCursorV1::new(space_id, chain.latest_generation(), chain.latest_hash());
    let peer_id = EndpointId::from(peer_key.public());
    let signed = SpaceAddressRecordV1::new(
        AddressRecordScope::new(space_id, peer_id),
        AddressRecordValidity::new(1, NOW_MS, NOW_MS + 600_000)?,
        data,
    )
    .sign(peer_key)?;
    let artifact = ControlArtifactV1::new(
        ControlArtifactKind::ADDRESS_RECORD,
        signed.canonical_bytes().to_vec(),
    )?;
    let push = ControlPageV1::new(space_id, false, vec![artifact])?;
    Ok(ControlRequestV1::new(vec![cursor])?
        .with_push_pages(vec![push])?
        .encode()?)
}

async fn send_control_raw(
    sender_key: SecretKey,
    target_addr: EndpointAddr,
    payload: Vec<u8>,
) -> TestResult<u8> {
    let sender = Endpoint::builder(presets::Minimal)
        .secret_key(sender_key)
        .relay_mode(RelayMode::Disabled)
        .clear_address_lookup()
        .bind()
        .await?;
    let conn = sender.connect(target_addr, CONTROL_ALPN).await?;
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(&payload).await?;
    send.finish()?;
    let (mut status, mut len) = ([0_u8; 1], [0_u8; 4]);
    recv.read_exact(&mut status).await?;
    recv.read_exact(&mut len).await?;
    let mut body = vec![0_u8; usize::try_from(u32::from_be_bytes(len))?];
    recv.read_exact(&mut body).await?;
    conn.close(0_u8.into(), b"");
    sender.close().await;
    Ok(status[0])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbound_lookup_failure_schedules_projection_and_unblocks_targeted_sync() -> TestResult {
    let f = setup_three_peer_fixture("inbound-fail-once", 0x91).await?;
    let payload = build_route_push(
        (&f.actor.store, f.space_id),
        (&f.target_key, f.target_endpoint.endpoint_data()?),
    )
    .await?;
    f.actor.maintenance.fail_once(
        FaultPoint::ControlLookupLoad,
        RuntimeError::from(StoreError::Io(std::io::ErrorKind::Interrupted.into())),
    );
    let actor_task = tokio::spawn(f.actor.run());
    let _ = f.handle.sync_control().await;

    let status = send_control_raw(f.sender_key, f.local_addr, payload).await?;
    assert_ne!(status, 0);

    let synced = tokio::time::timeout(
        Duration::from_secs(5),
        f.handle.sync_control_with(f.target_id),
    )
    .await;

    f.target_task.abort();
    f.target_endpoint.shutdown().await?;
    f.handle.shutdown().await?;
    actor_task.await??;
    f.store_task.await?;

    let synced = synced.map_err(|_| "targeted sync stalled waiting on unscheduled projection")?;
    assert!(
        synced.is_ok(),
        "targeted sync failed after Store recovered: {synced:?}"
    );
    assert!(f.target_calls.load(Ordering::SeqCst) >= 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retain_membership_error_schedules_projection_and_unblocks_targeted_sync() -> TestResult {
    let mut f = setup_three_peer_fixture("membership-err", 0x93).await?;
    let payload = build_route_push(
        (&f.actor.store, f.space_id),
        (&f.target_key, f.target_endpoint.endpoint_data()?),
    )
    .await?;
    let _ = f
        .actor
        .store
        .respond_control(crate::control_sync::ControlExchangeInput {
            local_endpoint_id: f.actor.state.endpoint_id,
            remote_endpoint_id: EndpointId::from(f.sender_key.public()),
            payload,
            now_ms: NOW_MS,
        })
        .await
        .map_err(|failure| failure.to_string())?;
    let rev = f.actor.store.revision().await?;
    let _ = f
        .actor
        .retain_membership_error(RuntimeError::new(RuntimeErrorKind::Control).after_commit(rev));
    assert!(
        !f.actor.maintenance.control_projections.is_empty(),
        "retain_membership_error must schedule control_projections"
    );

    let actor_task = tokio::spawn(f.actor.run());
    let synced = tokio::time::timeout(
        Duration::from_secs(5),
        f.handle.sync_control_with(f.target_id),
    )
    .await;

    f.target_task.abort();
    f.target_endpoint.shutdown().await?;
    f.handle.shutdown().await?;
    actor_task.await??;
    f.store_task.await?;

    let synced = synced.map_err(|_| "targeted sync stalled after retain_membership_error")?;
    assert!(synced.is_ok(), "targeted sync failed: {synced:?}");
    assert!(f.target_calls.load(Ordering::SeqCst) >= 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round_prepared_during_gated_inbound_commit_waits_for_lookup_revision() -> TestResult {
    let f = setup_three_peer_fixture("inbound-gate-window", 0x95).await?;
    let local_id = f.actor.state.endpoint_id;
    let payload = build_route_push(
        (&f.actor.store, f.space_id),
        (&f.target_key, f.target_endpoint.endpoint_data()?),
    )
    .await?;
    let actor_task = tokio::spawn(f.actor.run());
    let _ = f.handle.sync_control().await;

    let (entered, release) = super::inbound::arm_inbound_control_gate(local_id);
    let inbound_task = tokio::spawn(send_control_raw(f.sender_key, f.local_addr, payload));
    tokio::time::timeout(Duration::from_secs(5), entered).await??;

    let sync_handle = f.handle.clone();
    let target_id = f.target_id;
    let mut sync_task = tokio::spawn(async move { sync_handle.sync_control_with(target_id).await });
    let premature = tokio::time::timeout(Duration::from_millis(500), &mut sync_task).await;
    assert!(
        premature.is_err(),
        "round prepared in pre-completion inbound window dialed with stale lookup: {premature:?}"
    );
    assert_eq!(f.target_calls.load(Ordering::SeqCst), 0);

    let _ = release.send(());
    let inbound_status = tokio::time::timeout(Duration::from_secs(5), inbound_task).await???;
    assert_eq!(inbound_status, 0);
    let synced = tokio::time::timeout(Duration::from_secs(5), sync_task).await??;

    f.target_task.abort();
    f.target_endpoint.shutdown().await?;
    f.handle.shutdown().await?;
    actor_task.await??;
    f.store_task.await?;

    assert!(
        synced.is_ok(),
        "targeted sync failed after inbound lookup installed: {synced:?}"
    );
    assert!(f.target_calls.load(Ordering::SeqCst) >= 1);
    Ok(())
}
