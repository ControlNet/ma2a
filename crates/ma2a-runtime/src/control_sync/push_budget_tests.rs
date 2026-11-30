//! Many Spaces sharing one peer still converge through pull rounds when pushes do not fit.

use std::collections::BTreeSet;

use iroh::SecretKey;
use ma2a_core::{
    AddressEndpointDataV1, AddressRecordScope, AddressRecordValidity, EndpointId,
    MAX_CONTROL_BATCH_BYTES, SpaceAddressRecordV1, SpaceAuthorizationView, SpaceId,
    SpaceManifestMembership, SpaceMemberV1, SpacePolicyV1,
};
use ma2a_store::{
    AddressRecordTarget, AddressRecordValidation, OwnedSpaceUpdate, Repository, SpaceCreation,
    StoreConfig, ValidatedAddressRecord,
};

use super::{
    ControlExchangeInput, ControlRoundRequest, ControlRoundScope, SPACES_PER_REQUEST,
    apply_response, prepare_round, respond,
    respond_tests::full_record_data,
    round_tests::{TempState, TestResult, member},
};

fn sign_and_store_address(
    repository: &mut Repository,
    (space_id, authorization): (SpaceId, &SpaceAuthorizationView),
    (key, sequence, data): (&SecretKey, u64, AddressEndpointDataV1),
) -> TestResult {
    let endpoint_id = EndpointId::from(key.public());
    let record = SpaceAddressRecordV1::new(
        AddressRecordScope::new(space_id, endpoint_id),
        AddressRecordValidity::new(sequence, 12 + sequence, 100)?,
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

fn seed_shared_spaces(
    (sender_repo, receiver_repo): (&mut Repository, &mut Repository),
    (sender, receiver): (&SecretKey, &SecretKey),
) -> TestResult<(BTreeSet<SpaceId>, usize)> {
    let sender_id = EndpointId::from(sender.public());
    let receiver_id = EndpointId::from(receiver.public());
    let mut members = vec![
        member(sender_id, "sender")?,
        member(receiver_id, "receiver")?,
    ];
    members.sort_by_key(SpaceMemberV1::endpoint_id);
    let empty = AddressEndpointDataV1::new(Vec::new())?;
    let (full_data, full_len) = full_record_data(sender)?;
    let mut expected_spaces = BTreeSet::new();

    for _ in 0..SPACES_PER_REQUEST {
        let created = sender_repo.create_owned_space(&SpaceCreation::new(
            10,
            member(sender_id, "sender")?,
            SpacePolicyV1::phase_one_default(),
        ))?;
        let advanced = sender_repo.advance_owned_space(&OwnedSpaceUpdate::new(
            created.space_id(),
            11,
            SpaceManifestMembership::new(members.clone(), Vec::new()),
        ))?;
        receiver_repo.persist_space_chain(advanced.chain())?;
        let authorization = SpaceAuthorizationView::from_chain(advanced.chain());
        let space = (created.space_id(), &authorization);
        sign_and_store_address(sender_repo, space, (receiver, 1, empty.clone()))?;
        sign_and_store_address(sender_repo, space, (sender, 2, full_data.clone()))?;
        sign_and_store_address(receiver_repo, space, (sender, 1, empty.clone()))?;
        expected_spaces.insert(created.space_id());
    }
    Ok((expected_spaces, full_len))
}

fn run_pull_round(
    (receiver_repo, sender_repo): (&mut Repository, &mut Repository),
    (receiver_id, sender_id): (EndpointId, EndpointId),
    rotation: usize,
) -> TestResult {
    let pull_round = prepare_round(
        receiver_repo,
        &ControlRoundRequest {
            local_endpoint_id: receiver_id,
            rotation,
            now_ms: 50,
            scope: ControlRoundScope::all(),
        },
    )?;
    for prepared in pull_round
        .into_iter()
        .filter(|prepared| prepared.peer == sender_id)
    {
        assert!(prepared.request.len() <= MAX_CONTROL_BATCH_BYTES);
        let outcome = respond(
            sender_repo,
            &ControlExchangeInput {
                local_endpoint_id: sender_id,
                remote_endpoint_id: receiver_id,
                payload: prepared.request,
                now_ms: 50,
            },
        )
        .map_err(|failure| failure.to_string())?;
        let response = outcome.response.map_err(|failure| failure.to_string())?;
        assert!(response.len() <= MAX_CONTROL_BATCH_BYTES);
        apply_response(
            receiver_repo,
            &ControlExchangeInput {
                local_endpoint_id: receiver_id,
                remote_endpoint_id: sender_id,
                payload: response,
                now_ms: 50,
            },
            &prepared.spaces,
        )
        .map_err(|failure| failure.to_string())?;
    }
    Ok(())
}

fn converged_spaces(
    repository: &Repository,
    (receiver_id, sender_id): (EndpointId, EndpointId),
    full_len: usize,
) -> TestResult<BTreeSet<SpaceId>> {
    let mut converged = BTreeSet::new();
    for state in repository.control_spaces_for(receiver_id)? {
        if state.address_records().iter().any(|record| {
            record.endpoint_id() == sender_id
                && record.sequence() == 2
                && record.signed_record().len() == full_len
        }) {
            converged.insert(state.chain().space_id());
        }
    }
    Ok(converged)
}

#[test]
fn many_shared_spaces_converge_through_pull_rounds_when_pushes_do_not_fit() -> TestResult {
    // Given: 63 Spaces shared by sender and receiver at generation 1, where sender advances every
    // Space's local address record to a full-sized sequence-2 record that cannot all fit inside
    // one 1 MiB push request.
    let sender_state = TempState::new("push-pull-converge-sender")?;
    let receiver_state = TempState::new("push-pull-converge-receiver")?;
    let mut sender_repo = Repository::open(&StoreConfig::new(&sender_state.0))?;
    let mut receiver_repo = Repository::open(&StoreConfig::new(&receiver_state.0))?;
    let sender = SecretKey::from_bytes(&[0x71; 32]);
    let receiver = SecretKey::from_bytes(&[0x72; 32]);
    let sender_id = EndpointId::from(sender.public());
    let receiver_id = EndpointId::from(receiver.public());
    let (expected_spaces, full_len) =
        seed_shared_spaces((&mut sender_repo, &mut receiver_repo), (&sender, &receiver))?;

    // When: sender prepares one request to receiver (within the 1 MiB budget, without all pushes
    // fitting) and receiver handles it.
    let sender_round = prepare_round(
        &sender_repo,
        &ControlRoundRequest {
            local_endpoint_id: sender_id,
            rotation: 0,
            now_ms: 50,
            scope: ControlRoundScope::all(),
        },
    )?;
    let [push_prepared] = sender_round
        .into_iter()
        .filter(|prepared| prepared.peer == receiver_id)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|requests: Vec<_>| format!("expected 1 sender request, got {}", requests.len()))?;
    assert!(push_prepared.request.len() <= MAX_CONTROL_BATCH_BYTES);
    let push_outcome = respond(
        &mut receiver_repo,
        &ControlExchangeInput {
            local_endpoint_id: receiver_id,
            remote_endpoint_id: sender_id,
            payload: push_prepared.request,
            now_ms: 50,
        },
    )
    .map_err(|failure| failure.to_string())?;
    let _push_response = push_outcome
        .response
        .map_err(|failure| failure.to_string())?;
    assert!(
        converged_spaces(&receiver_repo, (receiver_id, sender_id), full_len)?.len()
            < SPACES_PER_REQUEST,
        "all 63 full-sized pushes must not fit in a single 1 MiB request"
    );

    // Then: pull rounds from receiver to sender converge every Space within the 1 MiB limit.
    for round_index in 0..4 {
        run_pull_round(
            (&mut receiver_repo, &mut sender_repo),
            (receiver_id, sender_id),
            round_index,
        )?;
        if converged_spaces(&receiver_repo, (receiver_id, sender_id), full_len)? == expected_spaces
        {
            break;
        }
    }

    assert_eq!(
        converged_spaces(&receiver_repo, (receiver_id, sender_id), full_len)?,
        expected_spaces
    );
    Ok(())
}
