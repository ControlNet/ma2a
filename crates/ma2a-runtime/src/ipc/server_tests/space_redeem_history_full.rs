//! Redemption at the Space history limit refuses without effect and releases `RequestId`.
use ma2a_core::{
    EndpointId, MemberCapabilities, RequestId, SpaceAuthoritySecret, SpaceManifestMembership,
    SpaceMemberV1,
};
use ma2a_store::{OwnedSpaceUpdate, Repository};
use tokio::time::timeout;

use super::{
    space_redeem_support::{
        PROMPT, ServedRuntime, call_json, create_space_and_invite, invitation_row,
    },
    *,
};
use crate::{EnrollmentAttempt, EnrollmentErrorCode};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redemption_at_history_limit_releases_the_request_id() -> TestResult {
    // Given: an owned Space advanced to generation 239 and an unused valid invitation.
    let owner = ServedRuntime::start("redeem-history-owner").await?;
    let candidate = ServedRuntime::start("redeem-history-cand").await?;
    let (create_req, invite_req) = ("e1".repeat(16), "e2".repeat(16));
    let (_, ticket_str, ticket) =
        create_space_and_invite(&owner, "history-full", (&create_req, &invite_req)).await?;
    let space = ticket.space_id();
    let owner_state = owner.stop_preserving_state().await?;
    let owner_config = StoreConfig::new(&owner_state.0);
    {
        let mut repo = Repository::open(&owner_config)?;
        let initial = repo.load_space_chain(space)?.ok_or("owner chain missing")?;
        let owner_member = initial
            .members()
            .first()
            .ok_or("owner member missing")?
            .clone();
        let peer_key = SpaceAuthoritySecret::from_bytes([99; 32]).public_key();
        let peer_id = EndpointId::try_from(peer_key.as_bytes().as_slice())?;
        for generation in 1..=239_u64 {
            let mut members = vec![
                owner_member.clone(),
                SpaceMemberV1::new(
                    peer_id,
                    format!("p-{generation}"),
                    MemberCapabilities::new(true, false),
                )?,
            ];
            members.sort_by_key(SpaceMemberV1::endpoint_id);
            repo.advance_owned_space(&OwnedSpaceUpdate::new(
                space,
                1_000_000 + generation,
                SpaceManifestMembership::new(members, Vec::new()),
            ))?;
        }
    }
    let owner_runtime = Runtime::start(owner_config.clone()).await?;

    // When (1): the candidate redeems over IPC while generation 239 leaves no room.
    let req_id = "e3".repeat(16);
    let redeem_cmd = api::decode_command(&serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "operation": "space_redeem",
        "request_id": req_id,
        "invitation": ticket_str,
    }))?)?;
    let request_id = redeem_cmd.request_id().ok_or("request id missing")?;
    let refused: serde_json::Value =
        serde_json::from_slice(&timeout(PROMPT, candidate.client.call(&redeem_cmd)).await??)?;

    // Then (1): refused as conflict without effect, releasing the request ID and keeping ticket.
    assert_eq!(
        refused.get("error").and_then(serde_json::Value::as_str),
        Some(ProtocolError::CONFLICT.name()),
        "{refused}"
    );
    assert_eq!(refused.get("remediation"), Some(&serde_json::Value::Null));
    assert_eq!(
        candidate
            .runtime
            .handle()
            .mutation_replay(request_id)
            .await?,
        None
    );
    assert_eq!(
        Repository::open(&owner_config)?
            .load_space_chain(space)?
            .ok_or("chain missing")?
            .latest_generation(),
        239
    );
    assert_eq!(invitation_row(&owner_config, &ticket.invitation_id())?.0, 0);

    // And (2): direct runtime call surfaces SPACE_HISTORY_FULL, and reusing RequestId succeeds.
    let direct = candidate
        .runtime
        .handle()
        .redeem_enrollment(EnrollmentAttempt::new(
            ticket,
            RequestId::try_from([0xe4; 16].as_slice())?,
            "cand".to_owned(),
        ))
        .await
        .err()
        .ok_or("history-full redemption must fail")?;
    assert_eq!(direct.code(), EnrollmentErrorCode::SPACE_HISTORY_FULL);

    let space_created = call_json(
        &candidate.client,
        serde_json::json!({
            "version": 1,
            "operation": "space_create",
            "request_id": req_id,
            "name": "after-refusal",
        }),
    )
    .await?;
    assert_eq!(space_created.get("error"), None, "{space_created}");

    timeout(PROMPT, owner_runtime.shutdown()).await??;
    candidate.shutdown().await
}
