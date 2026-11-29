//! Request-side push pages redistribute unused batch space instead of holding busy Spaces back.

use iroh::SecretKey;
use ma2a_core::{
    AddressEndpointDataV1, AddressRecordScope, AddressRecordValidity, ControlArtifactKind,
    ControlRequestV1, EndpointId, MAX_CONTROL_BATCH_BYTES, SpaceAddressRecordV1,
    SpaceAuthorizationView, SpaceId, SpaceManifestMembership, SpaceMemberV1, SpacePolicyV1,
};
use ma2a_store::{
    AddressRecordTarget, AddressRecordValidation, OwnedSpaceUpdate, Repository, SpaceCreation,
    StoreConfig, ValidatedAddressRecord,
};

use super::{
    ControlRoundRequest, ControlRoundScope, SPACES_PER_REQUEST, prepare_round,
    respond_tests::full_record_data,
    round_tests::{TempState, TestResult, member},
};

#[derive(Clone, Copy)]
struct FourMembers<'a> {
    local: &'a SecretKey,
    peer: &'a SecretKey,
    extras: &'a [SecretKey; 2],
}

impl FourMembers<'_> {
    fn sorted_members(self) -> TestResult<Vec<SpaceMemberV1>> {
        let [extra_zero, extra_one] = self.extras;
        let mut members = vec![
            member(EndpointId::from(self.local.public()), "local")?,
            member(EndpointId::from(self.peer.public()), "peer")?,
            member(EndpointId::from(extra_zero.public()), "extra-0")?,
            member(EndpointId::from(extra_one.public()), "extra-1")?,
        ];
        members.sort_by_key(SpaceMemberV1::endpoint_id);
        Ok(members)
    }
}

fn grow_chain_to_bytes(
    repository: &mut Repository,
    space_id: SpaceId,
    group: FourMembers<'_>,
) -> TestResult<usize> {
    let members = group.sorted_members()?;
    let mut timestamp = 20_u64;
    loop {
        let chain = repository
            .load_space_chain(space_id)?
            .ok_or("active space chain missing")?;
        let chain_bytes: usize = chain
            .manifests()
            .iter()
            .map(|manifest| manifest.canonical_bytes().len() + 5)
            .sum();
        if chain_bytes >= 25_000 {
            return Ok(chain.manifests().len());
        }
        timestamp += 1;
        repository.advance_owned_space(&OwnedSpaceUpdate::new(
            space_id,
            timestamp,
            SpaceManifestMembership::new(members.clone(), Vec::new()),
        ))?;
    }
}

fn sign_and_store_address(
    repository: &mut Repository,
    (space_id, authorization): (SpaceId, &SpaceAuthorizationView),
    (key, data): (&SecretKey, AddressEndpointDataV1),
) -> TestResult {
    let endpoint_id = EndpointId::from(key.public());
    let record = SpaceAddressRecordV1::new(
        AddressRecordScope::new(space_id, endpoint_id),
        AddressRecordValidity::new(1, 12, 100)?,
        data,
    )
    .sign(key)?;
    let validated = ValidatedAddressRecord::parse(
        record.canonical_bytes(),
        AddressRecordValidation::new(
            AddressRecordTarget::new(space_id, endpoint_id),
            authorization,
            50,
        ),
    )?;
    repository.advance_validated_address(&validated)?;
    Ok(())
}

/// Creates a 4-member Space (`local`, `peer`, plus two peers) with fresh address records for all
/// four members so its cursor carries four entries.
fn share_four_member_space(
    repository: &mut Repository,
    group: FourMembers<'_>,
    local_data: Option<AddressEndpointDataV1>,
) -> TestResult<SpaceId> {
    let [extra_zero, extra_one] = group.extras;
    let local_id = EndpointId::from(group.local.public());
    let created = repository.create_owned_space(&SpaceCreation::new(
        10,
        member(local_id, "local")?,
        SpacePolicyV1::phase_one_default(),
    ))?;
    let advanced = repository.advance_owned_space(&OwnedSpaceUpdate::new(
        created.space_id(),
        11,
        SpaceManifestMembership::new(group.sorted_members()?, Vec::new()),
    ))?;
    let authorization = SpaceAuthorizationView::from_chain(advanced.chain());
    let empty = AddressEndpointDataV1::new(Vec::new())?;
    let space = (created.space_id(), &authorization);
    sign_and_store_address(repository, space, (group.peer, empty.clone()))?;
    sign_and_store_address(repository, space, (extra_zero, empty.clone()))?;
    sign_and_store_address(repository, space, (extra_one, empty.clone()))?;
    sign_and_store_address(
        repository,
        space,
        (group.local, local_data.unwrap_or(empty)),
    )?;
    Ok(created.space_id())
}

#[test]
fn peer_request_redistributes_unused_push_budget_to_a_busy_space() -> TestResult {
    // Given: 63 shared Spaces (62 quiet 4-member Spaces, 1 active Space with a >25 KiB manifest
    // chain and a full-sized local address record). After 63 4-member cursors, the flat equal
    // share is below both a full address record and the active Space's manifest chain.
    let state = TempState::new("push-busy-space")?;
    let mut repository = Repository::open(&StoreConfig::new(&state.0))?;
    let local = SecretKey::from_bytes(&[0x11; 32]);
    let local_id = EndpointId::from(local.public());
    let peer = SecretKey::from_bytes(&[0x22; 32]);
    let extras = [
        SecretKey::from_bytes(&[0x33; 32]),
        SecretKey::from_bytes(&[0x44; 32]),
    ];
    let (full_data, record_len) = full_record_data(&local)?;

    let group = FourMembers {
        local: &local,
        peer: &peer,
        extras: &extras,
    };
    for _ in 0..(SPACES_PER_REQUEST - 1) {
        share_four_member_space(&mut repository, group, None)?;
    }
    let active_space_id = share_four_member_space(&mut repository, group, Some(full_data))?;
    let active_manifest_count = grow_chain_to_bytes(&mut repository, active_space_id, group)?;

    // When
    let round = prepare_round(
        &repository,
        &ControlRoundRequest {
            local_endpoint_id: local_id,
            rotation: 0,
            now_ms: 50,
            scope: ControlRoundScope::all(),
        },
    )?;

    // Then: one valid request to `peer` within the 1 MiB limit, carrying the active Space's full
    // manifest chain and full-sized local address record with `has_more() == false`.
    let peer_id = EndpointId::from(peer.public());
    let peer_requests: Vec<_> = round
        .into_iter()
        .filter(|prepared| prepared.peer == peer_id)
        .collect();
    let [prepared] = peer_requests.as_slice() else {
        return Err(format!("expected 1 request for peer, got {}", peer_requests.len()).into());
    };
    assert!(prepared.request.len() <= MAX_CONTROL_BATCH_BYTES);
    let request = ControlRequestV1::decode(&prepared.request)?;
    assert_eq!(request.cursors().len(), SPACES_PER_REQUEST);
    let active_page = request
        .push_pages()
        .iter()
        .find(|page| page.space_id() == active_space_id)
        .ok_or("active Space push page missing")?;
    assert!(
        !active_page.has_more(),
        "active Space push page was truncated"
    );
    let pushed_manifests = active_page
        .artifacts()
        .iter()
        .filter(|artifact| artifact.kind() == ControlArtifactKind::MANIFEST)
        .count();
    let pushed_addresses: Vec<_> = active_page
        .artifacts()
        .iter()
        .filter(|artifact| artifact.kind() == ControlArtifactKind::ADDRESS_RECORD)
        .collect();
    assert_eq!(pushed_manifests, active_manifest_count);
    let [pushed_address] = pushed_addresses.as_slice() else {
        return Err(format!(
            "expected 1 pushed address record, got {}",
            pushed_addresses.len()
        )
        .into());
    };
    assert_eq!(pushed_address.signed_bytes().len(), record_len);
    Ok(())
}

#[test]
fn peer_request_delivers_full_sized_local_records_across_63_spaces() -> TestResult {
    // Given: 63 4-member Spaces each holding a full-sized local address record, where the flat
    // equal share after cursors is too small for even one full-sized record.
    let state = TempState::new("push-all-full-records")?;
    let mut repository = Repository::open(&StoreConfig::new(&state.0))?;
    let local = SecretKey::from_bytes(&[0x51; 32]);
    let local_id = EndpointId::from(local.public());
    let peer = SecretKey::from_bytes(&[0x52; 32]);
    let extras = [
        SecretKey::from_bytes(&[0x53; 32]),
        SecretKey::from_bytes(&[0x54; 32]),
    ];
    let (full_data, _) = full_record_data(&local)?;
    for _ in 0..SPACES_PER_REQUEST {
        share_four_member_space(
            &mut repository,
            FourMembers {
                local: &local,
                peer: &peer,
                extras: &extras,
            },
            Some(full_data.clone()),
        )?;
    }

    // When
    let round = prepare_round(
        &repository,
        &ControlRoundRequest {
            local_endpoint_id: local_id,
            rotation: 0,
            now_ms: 50,
            scope: ControlRoundScope::all(),
        },
    )?;

    // Then: the request to `peer` fits 1 MiB and carries as many full-sized records as fit the
    // batch instead of dropping every one of them.
    let peer_id = EndpointId::from(peer.public());
    let peer_requests: Vec<_> = round
        .into_iter()
        .filter(|prepared| prepared.peer == peer_id)
        .collect();
    let [prepared] = peer_requests.as_slice() else {
        return Err(format!("expected 1 request for peer, got {}", peer_requests.len()).into());
    };
    assert!(prepared.request.len() <= MAX_CONTROL_BATCH_BYTES);
    let request = ControlRequestV1::decode(&prepared.request)?;
    let pushed_records = request
        .push_pages()
        .iter()
        .flat_map(ma2a_core::ControlPageV1::artifacts)
        .filter(|artifact| artifact.kind() == ControlArtifactKind::ADDRESS_RECORD)
        .count();
    assert!(
        pushed_records >= 60,
        "expected >= 60 full-sized local address records, got {pushed_records}"
    );
    Ok(())
}
