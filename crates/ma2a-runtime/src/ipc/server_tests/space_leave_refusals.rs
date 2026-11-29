//! Departure authority maps pre-commit request refusals to `REJECTED` (`conflict`).
use std::time::Duration;

use ma2a_core::{
    InviteEntropy, RequestId, SpaceAuthoritySecret, SpaceId, SpaceManifestLink,
    SpaceManifestMembership, SpaceManifestV1, SpaceRevocationV1,
};
use ma2a_store::{
    DepartureRequest, KeyKind, KeyReference, KeyStore, MAX_BOUND_DEPARTURES, OwnedSpaceUpdate,
    Repository, StoreConfig,
};
use tokio::time::timeout;

use super::{
    space_redeem_support::{ServedRuntime, call_json},
    *,
};
use crate::{EnrollmentAttempt, EnrollmentCreation, SpaceDepartureErrorCode};

#[path = "space_leave_revocation_ceiling.rs"]
mod revocation_ceiling;

pub(super) const PROMPT: Duration = Duration::from_secs(10);

pub(super) fn now_ms() -> TestResult<u64> {
    Ok(u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis(),
    )?)
}

pub(super) async fn enroll_member(
    (owner, member): (&Runtime, &Runtime),
    space: SpaceId,
    req_byte: u8,
) -> TestResult {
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
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn departure_receipts_full_is_rejected_as_conflict() -> TestResult {
    // Given: member M enrolled in a Space, then revoked on the owner with 8 receipts bound.
    let owner_state = TempState::new_named("leave-receipts-owner")?;
    let owner_config = StoreConfig::new(&owner_state.0);
    let owner = Runtime::start(owner_config.clone()).await?;
    let member = ServedRuntime::start("leave-receipts-member").await?;
    let space = owner
        .handle()
        .create_owned_space("receipts-full".to_owned())
        .await?;
    let member_id = member.runtime.handle().status().await?.endpoint_id();
    enroll_member((&owner, &member.runtime), space, 0xc1).await?;
    timeout(PROMPT, owner.shutdown()).await??;
    {
        let mut repo = Repository::open(&owner_config)?;
        let chain = repo.load_space_chain(space)?.ok_or("owner chain missing")?;
        let members = chain
            .members()
            .iter()
            .filter(|entry| entry.endpoint_id() != member_id)
            .cloned()
            .collect::<Vec<_>>();
        let mut revocations = chain.revocations().to_vec();
        revocations.push(SpaceRevocationV1::new(member_id));
        revocations.sort_by_key(|revocation| revocation.endpoint_id());
        let advanced = repo.advance_owned_space(&OwnedSpaceUpdate::new(
            space,
            now_ms()?,
            SpaceManifestMembership::new(members, revocations),
        ))?;
        let removal_gen = advanced.chain().latest_generation();
        for index in 1..=u8::try_from(MAX_BOUND_DEPARTURES)? {
            let request_id = RequestId::try_from([0xd0 + index; 16].as_slice())?;
            repo.bind_departure_receipt(
                (space, removal_gen),
                DepartureRequest::new(member_id, request_id),
            )?;
        }
    }
    let owner = Runtime::start(owner_config).await?;

    // When: M sends a 9th distinct departure RequestId directly and via IPC.
    let direct = timeout(
        PROMPT,
        member
            .runtime
            .handle()
            .leave_space(space, RequestId::try_from([0xe1; 16].as_slice())?),
    )
    .await?
    .err()
    .ok_or("9th distinct departure request must be rejected")?;
    assert_eq!(direct.code(), SpaceDepartureErrorCode::REJECTED, "{direct}");

    let ipc_req_id = "e2".repeat(16);
    let ipc_cmd = api::decode_command(&serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "operation": "space_leave",
        "request_id": ipc_req_id,
        "space_id": api::encode_hex(space.as_bytes()),
    }))?)?;
    let ipc_request_id = ipc_cmd.request_id().ok_or("request id missing")?;
    let ipc: serde_json::Value =
        serde_json::from_slice(&timeout(PROMPT, member.client.call(&ipc_cmd)).await??)?;
    assert_eq!(
        ipc.get("error").and_then(serde_json::Value::as_str),
        Some(ProtocolError::CONFLICT.name()),
        "{ipc}"
    );
    assert_eq!(
        ipc.get("remediation"),
        Some(&serde_json::Value::Null),
        "{ipc}"
    );
    assert_eq!(
        member
            .runtime
            .handle()
            .mutation_replay(ipc_request_id)
            .await?,
        None
    );
    let reused = call_json(
        &member.client,
        serde_json::json!({
            "version": 1,
            "operation": "space_create",
            "request_id": ipc_req_id,
            "name": "after-departure-refusal",
        }),
    )
    .await?;
    assert_eq!(reused.get("error"), None, "{reused}");

    timeout(PROMPT, owner.shutdown()).await??;
    member.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn departure_at_generation_255_is_rejected_as_conflict() -> TestResult {
    // Given: member M enrolled in a Space whose authority history has reached generation 255.
    let owner_state = TempState::new_named("leave-gen255-owner")?;
    let owner_config = StoreConfig::new(&owner_state.0);
    let owner = Runtime::start(owner_config.clone()).await?;
    let member = ServedRuntime::start("leave-gen255-member").await?;
    let space = owner
        .handle()
        .create_owned_space("leave-gen255".to_owned())
        .await?;
    enroll_member((&owner, &member.runtime), space, 0xc2).await?;
    timeout(PROMPT, owner.shutdown()).await??;
    {
        let key_ref: String = rusqlite::Connection::open(owner_config.database_path())?.query_row(
            "SELECT authority_key_ref FROM spaces WHERE space_id = ?1",
            [space.as_bytes().as_slice()],
            |row| row.get(0),
        )?;
        let secret_bytes = KeyStore::open(&owner_state.0)?
            .read(KeyKind::SpaceAuthority, &KeyReference::parse(&key_ref)?)?;
        let secret = SpaceAuthoritySecret::try_from_bytes(secret_bytes.as_bytes())?;
        let mut repo = Repository::open(&owner_config)?;
        let mut chain = repo.load_space_chain(space)?.ok_or("owner chain missing")?;
        let members = chain.members().to_vec();
        let base_time = now_ms()?;
        for generation in 2..=255_u64 {
            let manifest = SpaceManifestV1::new(
                SpaceManifestLink::new(space, generation, chain.latest_hash()),
                base_time + generation,
                SpaceManifestMembership::new(members.clone(), Vec::new()),
            )?
            .sign(&secret)?;
            chain.apply(&manifest)?;
        }
        let persisted = repo.persist_space_chain(&chain)?;
        assert_eq!(persisted.error(), None);
        assert_eq!(
            repo.load_space_chain(space)?
                .ok_or("owner chain missing")?
                .latest_generation(),
            255
        );
    }
    let owner = Runtime::start(owner_config).await?;

    // When: M sends a departure request while the Space has no generation left to sign.
    let direct = timeout(
        PROMPT,
        member
            .runtime
            .handle()
            .leave_space(space, RequestId::try_from([0xe3; 16].as_slice())?),
    )
    .await?
    .err()
    .ok_or("departure at generation 255 must be rejected")?;
    assert_eq!(direct.code(), SpaceDepartureErrorCode::REJECTED, "{direct}");

    let ipc_cmd = api::decode_command(&serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "operation": "space_leave",
        "request_id": "e4".repeat(16),
        "space_id": api::encode_hex(space.as_bytes()),
    }))?)?;
    let ipc_request_id = ipc_cmd.request_id().ok_or("request id missing")?;
    let ipc: serde_json::Value =
        serde_json::from_slice(&timeout(PROMPT, member.client.call(&ipc_cmd)).await??)?;
    assert_eq!(
        ipc.get("error").and_then(serde_json::Value::as_str),
        Some(ProtocolError::CONFLICT.name()),
        "{ipc}"
    );
    assert_eq!(
        ipc.get("remediation"),
        Some(&serde_json::Value::Null),
        "{ipc}"
    );
    assert_eq!(
        member
            .runtime
            .handle()
            .mutation_replay(ipc_request_id)
            .await?,
        None
    );

    timeout(PROMPT, owner.shutdown()).await??;
    member.shutdown().await
}
