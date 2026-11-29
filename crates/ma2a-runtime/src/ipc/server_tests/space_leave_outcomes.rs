//! Departure distinguishes pre-admission busy refusals, status 255, response loss, and rejection.
use std::time::Duration;

use ma2a_core::{InviteEntropy, RequestId, SpaceId};
use ma2a_net::ENROLLMENT_ALPN;
use ma2a_store::Repository;
use tokio::time::timeout;

use super::*;
use crate::{EnrollmentAttempt, EnrollmentCreation};

#[path = "space_leave_not_a_member.rs"]
mod not_a_member;
#[path = "space_leave_outcomes_scripted.rs"]
mod scripted;

pub(super) const PROMPT: Duration = Duration::from_secs(10);

pub(super) fn leave_command(space: SpaceId, request: &str) -> TestResult<api::Command> {
    let space_hex = api::encode_hex(space.as_bytes());
    Ok(api::decode_command(
        format!(
            r#"{{"version":1,"operation":"space_leave","request_id":"{request}","space_id":"{space_hex}"}}"#
        )
        .as_bytes(),
    )?)
}

use iroh::{Endpoint, RelayMode, endpoint::presets};

pub(super) async fn minimal_endpoint() -> TestResult<Endpoint> {
    Ok(Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_address_lookup()
        .bind()
        .await?)
}

pub(super) async fn enroll_pair(
    owner_dir: &TempState,
    member_dir: &TempState,
    req_byte: u8,
) -> TestResult<(Runtime, Runtime, SpaceId)> {
    let owner = Runtime::start(StoreConfig::new(&owner_dir.0)).await?;
    let member = Runtime::start(StoreConfig::new(&member_dir.0)).await?;
    let space = owner
        .handle()
        .create_owned_space("leave-outcomes".to_owned())
        .await?;
    let ticket = owner
        .handle()
        .create_enrollment_invite(EnrollmentCreation::new(
            space,
            300_000,
            InviteEntropy::random()?,
        )?)
        .await?;
    member
        .handle()
        .redeem_enrollment(EnrollmentAttempt::new(
            ticket,
            RequestId::try_from([req_byte; 16].as_slice())?,
            "member".to_owned(),
        ))
        .await?;
    Ok((owner, member, space))
}

pub(super) async fn serve_member(
    dir: &TempState,
    member: &Runtime,
) -> TestResult<(LiveServer, LocalApiClient)> {
    let paths = IpcPaths::new(&dir.0)?;
    let control = CurrentUserRuntime::open_at(
        &dir.0,
        std::sync::Arc::new(SystemClock::default()),
        WebAuthConfig::default(),
    )
    .await?;
    let server = LiveServer::spawn(
        LocalApiServer::bind_for_launch(paths.clone(), member.handle(), control, None).await?,
    );
    Ok((server, LocalApiClient::new(paths)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_authority_releases_the_departure_request_id_for_retry() -> TestResult {
    // Given: an owner and member enrolled in a Space, with the member served over IPC.
    let owner_state = TempState::new_named("leave-busy-owner")?;
    let member_state = TempState::new_named("leave-busy-member")?;
    let (owner, member, space) = enroll_pair(&owner_state, &member_state, 0xb1).await?;
    let owner_config = StoreConfig::new(&owner_state.0);
    let before_generation = Repository::open(&owner_config)?
        .load_space_chain(space)?
        .ok_or("owner chain missing")?
        .latest_generation();
    let (server, client) = serve_member(&member_state, &member).await?;

    // Saturate the owner's 32-connection global enrollment admission limit (4 peers x 8).
    let owner_addr = owner.handle().status().await?.endpoint_addr;
    let mut flooders = Vec::new();
    let mut held = Vec::new();
    for _ in 0..4 {
        let peer = minimal_endpoint().await?;
        for _ in 0..8 {
            held.push(timeout(PROMPT, peer.connect(owner_addr.clone(), ENROLLMENT_ALPN)).await??);
        }
        flooders.push(peer);
    }
    let probe_peer = minimal_endpoint().await?;
    let probe = timeout(PROMPT, probe_peer.connect(owner_addr, ENROLLMENT_ALPN)).await??;
    timeout(PROMPT, probe.closed()).await?;
    probe_peer.close().await;

    // When: the member leaves while the authority is busy.
    let command = leave_command(space, "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2")?;
    let request_id = command.request_id().ok_or("request id missing")?;
    let refused: serde_json::Value =
        serde_json::from_slice(&timeout(PROMPT, client.call(&command)).await??)?;

    // Then: the refusal is retryable unavailable with no remediation and no replay fence.
    assert_eq!(
        refused.get("error").and_then(serde_json::Value::as_str),
        Some(ProtocolError::UNAVAILABLE.name()),
        "{refused}"
    );
    assert_eq!(refused.get("remediation"), Some(&serde_json::Value::Null));
    assert_eq!(member.handle().mutation_replay(request_id).await?, None);

    // And once permits are released, retrying with the same request ID completes once.
    for connection in held {
        connection.close(0_u8.into(), b"");
    }
    for peer in flooders {
        peer.close().await;
    }
    let completed: serde_json::Value =
        serde_json::from_slice(&timeout(PROMPT, client.call(&command)).await??)?;
    assert_eq!(completed.get("error"), None, "{completed}");
    assert_eq!(
        completed
            .pointer("/result/type")
            .and_then(serde_json::Value::as_str),
        Some("space_left")
    );
    let after_generation = Repository::open(&owner_config)?
        .load_space_chain(space)?
        .ok_or("owner chain missing")?
        .latest_generation();
    assert_eq!(after_generation, before_generation + 1);
    assert!(!member.handle().status().await?.memberships.contains(&space));

    server.cancel().await?;
    timeout(PROMPT, owner.shutdown()).await??;
    timeout(PROMPT, member.shutdown()).await??;
    Ok(())
}
