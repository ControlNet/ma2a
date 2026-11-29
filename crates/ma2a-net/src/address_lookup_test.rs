use std::{sync::Arc, thread};

use iroh_base::{SecretKey, TransportAddr};
use ma2a_core::{
    AddressEndpointDataV1, AddressRecordScope, AddressRecordValidity, MemberCapabilities,
    SignedSpaceGenesisV1, SpaceAddressRecordV1, SpaceAuthoritySecret, SpaceAuthorizationView,
    SpaceChain, SpaceGenesisIdentity, SpaceGenesisOwner, SpaceGenesisV1, SpaceManifestLink,
    SpaceManifestMembership, SpaceManifestV1, SpaceMemberV1, SpacePolicyV1, SpaceRevocationV1,
};

use super::{AddressLookupClock, SpaceAddressLookup};
use crate::{AddressRecordTarget, AddressRecordValidator, ValidatedAddressRecord};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const NOW_MS: u64 = 1_700_000_000_000;

#[derive(Debug)]
struct FixedClock;

impl AddressLookupClock for FixedClock {
    fn now_ms(&self) -> u64 {
        NOW_MS
    }
}

struct SpaceFixture {
    genesis: SignedSpaceGenesisV1,
    authority: SpaceAuthoritySecret,
    authorization: SpaceAuthorizationView,
}

fn space_fixture(
    owner: &SecretKey,
    marker: u8,
) -> Result<SpaceFixture, Box<dyn std::error::Error + Send + Sync>> {
    let authority = SpaceAuthoritySecret::from_bytes([marker; 32]);
    let member = SpaceMemberV1::new(
        owner.public().into(),
        format!("owner-{marker:02x}"),
        MemberCapabilities::new(true, false),
    )?;
    let genesis = SpaceGenesisV1::new(
        SpaceGenesisIdentity::new([marker.wrapping_add(1); 32], 1, authority.public_key())?,
        SpaceGenesisOwner::new(member, SpacePolicyV1::phase_one_default()),
    )
    .sign(&authority)?;
    let chain = SpaceChain::from_genesis(genesis.clone())?;
    Ok(SpaceFixture {
        genesis,
        authority,
        authorization: SpaceAuthorizationView::from_chain(&chain),
    })
}

fn add_member(
    fixture: &SpaceFixture,
    extra: &SecretKey,
) -> Result<(SpaceChain, [u8; 32], SpaceAuthorizationView), Box<dyn std::error::Error + Send + Sync>>
{
    let owner = fixture.genesis.genesis().initial_member().clone();
    let member = SpaceMemberV1::new(
        extra.public().into(),
        "extra".to_owned(),
        MemberCapabilities::new(true, false),
    )?;
    let manifest = SpaceManifestV1::new(
        SpaceManifestLink::new(fixture.genesis.space_id(), 1, fixture.genesis.chain_hash()),
        2,
        SpaceManifestMembership::new(vec![owner, member], Vec::new()),
    )?
    .sign(&fixture.authority)?;
    let mut chain = SpaceChain::from_genesis(fixture.genesis.clone())?;
    chain.apply(&manifest)?;
    let view = SpaceAuthorizationView::from_chain(&chain);
    Ok((chain, manifest.manifest_hash(), view))
}

fn revoke_member(
    fixture: &SpaceFixture,
    chain: &(SpaceChain, [u8; 32]),
    removed: &SecretKey,
) -> Result<SpaceAuthorizationView, Box<dyn std::error::Error + Send + Sync>> {
    let owner = fixture.genesis.genesis().initial_member().clone();
    let manifest = SpaceManifestV1::new(
        SpaceManifestLink::new(fixture.genesis.space_id(), 2, chain.1),
        3,
        SpaceManifestMembership::new(
            vec![owner],
            vec![SpaceRevocationV1::new(removed.public().into())],
        ),
    )?
    .sign(&fixture.authority)?;
    let mut next = chain.0.clone();
    next.apply(&manifest)?;
    Ok(SpaceAuthorizationView::from_chain(&next))
}

fn validated_record(
    authorization: &SpaceAuthorizationView,
    secret: &SecretKey,
    address: &str,
) -> Result<ValidatedAddressRecord, Box<dyn std::error::Error + Send + Sync>> {
    let scope = AddressRecordScope::new(authorization.space_id(), secret.public().into());
    let validity = AddressRecordValidity::new(1, NOW_MS - 1, NOW_MS + 599_999)?;
    let envelope = SpaceAddressRecordV1::new(
        scope,
        validity,
        AddressEndpointDataV1::new(vec![TransportAddr::Ip(address.parse()?)])?,
    )
    .sign(secret)?;
    let target = AddressRecordTarget::new(authorization.space_id(), secret.public().into());
    Ok(AddressRecordValidator::validate(
        envelope.canonical_bytes(),
        target.validation(authorization, NOW_MS),
    )?)
}

#[test]
fn replace_authorizations_prunes_removed_spaces_and_does_not_resurrect_stale_records() -> TestResult
{
    let target = SecretKey::from_bytes(&[0x51; 32]);
    let space_a = space_fixture(&target, 0x52)?;
    let space_b = space_fixture(&target, 0x53)?;
    let lookup = SpaceAddressLookup::with_clock(Arc::new(FixedClock));
    lookup.replace_authorizations(vec![
        space_a.authorization.clone(),
        space_b.authorization.clone(),
    ])?;
    lookup.cache(validated_record(
        &space_a.authorization,
        &target,
        "127.0.0.1:4301",
    )?)?;
    lookup.cache(validated_record(
        &space_b.authorization,
        &target,
        "127.0.0.1:4302",
    )?)?;
    assert_eq!(lookup.records.read().expect("records lock").len(), 2);

    // Removing Space B evicts its cached record.
    lookup.replace_authorizations(vec![space_a.authorization.clone()])?;
    {
        let records = lookup.records.read().expect("records lock");
        assert_eq!(records.len(), 1);
        assert!(records.contains_key(&(space_a.authorization.space_id(), target.public().into())));
        drop(records);
    }

    // Re-adding Space B does not resurrect the evicted record.
    lookup.replace_authorizations(vec![space_a.authorization, space_b.authorization])?;
    let resolved = lookup
        .resolve_endpoint(target.public())
        .ok_or("expected Space A record to remain")?;
    let addrs: Vec<_> = resolved.data.addrs().map(ToString::to_string).collect();
    assert_eq!(addrs, vec!["ip:127.0.0.1:4301"]);
    Ok(())
}

#[test]
fn replace_authorizations_prunes_revoked_members_while_keeping_remaining_members() -> TestResult {
    let kept = SecretKey::from_bytes(&[0x54; 32]);
    let revoked = SecretKey::from_bytes(&[0x55; 32]);
    let fixture = space_fixture(&kept, 0x56)?;
    let (chain_with_both, prev_hash, both_members) = add_member(&fixture, &revoked)?;
    let after_revocation = revoke_member(&fixture, &(chain_with_both, prev_hash), &revoked)?;

    let lookup = SpaceAddressLookup::with_clock(Arc::new(FixedClock));
    lookup.replace_authorizations(vec![both_members.clone()])?;
    lookup.cache(validated_record(&both_members, &kept, "127.0.0.1:4311")?)?;
    lookup.cache(validated_record(&both_members, &revoked, "127.0.0.1:4312")?)?;
    assert_eq!(lookup.records.read().expect("records lock").len(), 2);

    // Revoking `revoked` evicts only its record.
    lookup.replace_authorizations(vec![after_revocation])?;
    {
        let records = lookup.records.read().expect("records lock");
        assert_eq!(records.len(), 1);
        assert!(records.contains_key(&(fixture.genesis.space_id(), kept.public().into())));
        drop(records);
    }

    // Re-authorizing the member without re-caching does not resurrect the pruned record.
    lookup.replace_authorizations(vec![both_members])?;
    assert!(lookup.resolve_endpoint(kept.public()).is_some());
    assert!(lookup.resolve_endpoint(revoked.public()).is_none());
    Ok(())
}

#[test]
fn concurrent_replace_authorizations_and_resolve_endpoint_keep_consistent_lock_order() -> TestResult
{
    let target = SecretKey::from_bytes(&[0x57; 32]);
    let space_a = space_fixture(&target, 0x58)?;
    let space_b = space_fixture(&target, 0x59)?;
    let record_a = validated_record(&space_a.authorization, &target, "127.0.0.1:4321")?;
    let record_b = validated_record(&space_b.authorization, &target, "127.0.0.1:4322")?;
    let lookup = SpaceAddressLookup::with_clock(Arc::new(FixedClock));
    lookup.replace_authorizations(vec![
        space_a.authorization.clone(),
        space_b.authorization.clone(),
    ])?;

    let writer = {
        let lookup = lookup.clone();
        let (auth_a, auth_b) = (space_a.authorization.clone(), space_b.authorization);
        thread::spawn(move || {
            for step in 0..200 {
                let next = if step % 2 == 0 {
                    vec![auth_a.clone(), auth_b.clone()]
                } else {
                    vec![auth_a.clone()]
                };
                lookup.replace_authorizations(next).expect("replace");
            }
        })
    };
    let cacher = {
        let lookup = lookup.clone();
        thread::spawn(move || {
            for _ in 0..200 {
                lookup.cache(record_a.clone()).expect("cache a");
                lookup.cache(record_b.clone()).expect("cache b");
            }
        })
    };
    let reader = {
        let (lookup, public) = (lookup.clone(), target.public());
        thread::spawn(move || {
            for _ in 0..200 {
                let _resolved = lookup.resolve_endpoint(public);
            }
        })
    };

    writer.join().expect("writer thread");
    cacher.join().expect("cacher thread");
    reader.join().expect("reader thread");
    lookup.replace_authorizations(vec![space_a.authorization])?;
    let records = lookup.records.read().expect("records lock");
    assert!(
        records
            .keys()
            .all(|(space_id, _)| *space_id == space_a.genesis.space_id())
    );
    drop(records);
    Ok(())
}
