//! Legacy Space histories with 64 revocations refuse removal of a remaining member cleanly.
use ma2a_core::{
    EndpointId, MAX_SPACE_MEMBERS, MemberCapabilities, RequestId, SpaceAuthoritySecret, SpaceId,
    SpaceManifestLink, SpaceManifestMembership, SpaceManifestV1, SpaceMemberV1, SpaceRevocationV1,
};
use ma2a_store::{KeyKind, KeyReference, KeyStore, Repository, StoreConfig};
use tokio::time::timeout;

use super::{
    PROMPT, enroll_member, now_ms,
    space_redeem_support::{ServedRuntime, serve_runtime},
    *,
};
use crate::SpaceDepartureErrorCode;

fn build_sixty_four_revocation_history(
    owner_config: &StoreConfig,
    owner_dir: &TempState,
    space: SpaceId,
) -> TestResult<u64> {
    let key_ref: String = rusqlite::Connection::open(owner_config.database_path())?.query_row(
        "SELECT authority_key_ref FROM spaces WHERE space_id = ?1",
        [space.as_bytes().as_slice()],
        |row| row.get(0),
    )?;
    let secret_bytes = KeyStore::open(&owner_dir.0)?
        .read(KeyKind::SpaceAuthority, &KeyReference::parse(&key_ref)?)?;
    let secret = SpaceAuthoritySecret::try_from_bytes(secret_bytes.as_bytes())?;
    let mut repo = Repository::open(owner_config)?;
    let mut chain = repo.load_space_chain(space)?.ok_or("owner chain missing")?;
    let base_members = chain.members().to_vec();
    let base_time = now_ms()?;
    let mut generation = chain.latest_generation();
    let mut revocations = Vec::new();
    let batch_sizes = [MAX_SPACE_MEMBERS - base_members.len(), base_members.len()];
    let mut seed_offset = 0_u8;
    for batch_size in batch_sizes {
        let mut batch = Vec::with_capacity(batch_size);
        for index in 0..batch_size {
            let seed = seed_offset + u8::try_from(index)? + 1;
            let key = SpaceAuthoritySecret::from_bytes([seed; 32]).public_key();
            let endpoint = EndpointId::try_from(key.as_bytes().as_slice())?;
            batch.push(SpaceMemberV1::new(
                endpoint,
                format!("revoked-{seed}"),
                MemberCapabilities::new(true, false),
            )?);
        }
        seed_offset = seed_offset.saturating_add(u8::try_from(batch_size)?);
        let mut with_batch = base_members.clone();
        with_batch.extend(batch.iter().cloned());
        with_batch.sort_by_key(SpaceMemberV1::endpoint_id);
        generation += 1;
        let added = SpaceManifestV1::new(
            SpaceManifestLink::new(space, generation, chain.latest_hash()),
            base_time + generation,
            SpaceManifestMembership::new(with_batch, revocations.clone()),
        )?
        .sign(&secret)?;
        chain.apply(&added)?;

        revocations.extend(
            batch
                .iter()
                .map(|member| SpaceRevocationV1::new(member.endpoint_id())),
        );
        revocations.sort_by_key(|revocation| revocation.endpoint_id());
        generation += 1;
        let revoked = SpaceManifestV1::new(
            SpaceManifestLink::new(space, generation, chain.latest_hash()),
            base_time + generation,
            SpaceManifestMembership::new(base_members.clone(), revocations.clone()),
        )?
        .sign(&secret)?;
        chain.apply(&revoked)?;
    }
    let persisted = repo.persist_space_chain(&chain)?;
    assert_eq!(persisted.error(), None);
    assert_eq!(chain.revocations().len(), MAX_SPACE_MEMBERS);
    Ok(chain.latest_generation())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removal_with_64_revocations_refuses_cleanly_and_keeps_authority_alive() -> TestResult {
    // Given: an owned Space with 64 revocations and 1 active non-owner member M.
    let owner = ServedRuntime::start("leave-rev64-owner").await?;
    let member = ServedRuntime::start("leave-rev64-member").await?;
    let space = owner
        .runtime
        .handle()
        .create_owned_space("leave-rev64".to_owned())
        .await?;
    let member_id = member.runtime.handle().status().await?.endpoint_id();
    enroll_member((&owner.runtime, &member.runtime), space, 0xe5).await?;
    let owner_state = owner.stop_preserving_state().await?;
    let owner_config = StoreConfig::new(&owner_state.0);
    let legacy_gen = build_sixty_four_revocation_history(&owner_config, &owner_state, space)?;
    let owner_runtime = Runtime::start(owner_config.clone()).await?;
    let (owner_server, owner_client) = serve_runtime(&owner_state, &owner_runtime).await?;

    // When (1): the owner tries to revoke M locally over IPC.
    let revoke_cmd = api::decode_command(&serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "operation": "space_revoke",
        "request_id": "e6".repeat(16),
        "space_id": api::encode_hex(space.as_bytes()),
        "peer_endpoint_id": api::encode_hex(member_id.as_bytes()),
    }))?)?;
    let revoke_req_id = revoke_cmd.request_id().ok_or("request id missing")?;
    let revoke_resp: serde_json::Value =
        serde_json::from_slice(&timeout(PROMPT, owner_client.call(&revoke_cmd)).await??)?;
    assert_eq!(
        revoke_resp.get("error").and_then(serde_json::Value::as_str),
        Some(ProtocolError::CONFLICT.name()),
        "{revoke_resp}"
    );
    assert_eq!(
        revoke_resp.get("remediation"),
        Some(&serde_json::Value::Null),
        "{revoke_resp}"
    );
    assert_eq!(
        owner_runtime
            .handle()
            .mutation_replay(revoke_req_id)
            .await?,
        None
    );

    // When (2): M sends a remote departure directly and via IPC.
    let direct = timeout(
        PROMPT,
        member
            .runtime
            .handle()
            .leave_space(space, RequestId::try_from([0xe7; 16].as_slice())?),
    )
    .await?
    .err()
    .ok_or("departure past 64 revocations must be rejected")?;
    assert_eq!(direct.code(), SpaceDepartureErrorCode::REJECTED, "{direct}");

    let ipc_cmd = api::decode_command(&serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "operation": "space_leave",
        "request_id": "e8".repeat(16),
        "space_id": api::encode_hex(space.as_bytes()),
    }))?)?;
    let ipc_req_id = ipc_cmd.request_id().ok_or("request id missing")?;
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
        member.runtime.handle().mutation_replay(ipc_req_id).await?,
        None
    );

    // Then: the authority Runtime is still alive, answers status, and the generation is unchanged.
    timeout(PROMPT, owner_runtime.handle().status()).await??;
    assert_eq!(
        Repository::open(&owner_config)?
            .load_space_chain(space)?
            .ok_or("owner chain missing")?
            .latest_generation(),
        legacy_gen
    );

    owner_server.cancel().await?;
    timeout(PROMPT, owner_runtime.shutdown()).await??;
    member.shutdown().await
}
