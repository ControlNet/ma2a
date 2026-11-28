use std::{path::PathBuf, time::Duration};

use ma2a_core::{
    AddressEndpointDataV1, AddressRecordScope, AddressRecordValidity, MemberCapabilities,
    SpaceAddressRecordV1, SpaceAuthoritySecret, SpaceAuthorizationView, SpaceChain,
    SpaceGenesisOwner, SpaceGenesisV1, SpaceManifestLink, SpaceManifestMembership, SpaceManifestV1,
    SpaceMemberV1, SpacePolicyV1, SpaceRevocationV1,
};
use ma2a_store::{
    AddressRecordTarget, AddressRecordValidation, StoreConfig, ValidatedAddressRecord,
};
use tokio::sync::mpsc;

use crate::store::{STORE_CAPACITY, StoreBackend, StoreClient};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct TempState(PathBuf);

impl TempState {
    fn new(label: &str) -> TestResult<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce)?;
        let path = std::env::temp_dir().join(format!(
            "ma2a-store-lookup-m-{label}-{:016x}",
            u64::from_le_bytes(nonce)
        ));
        std::fs::create_dir(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self(path))
    }
}

impl Drop for TempState {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

fn build_enrollment_fixture(
    joiner_id: ma2a_core::EndpointId,
    now_ms: u64,
) -> TestResult<(
    ma2a_core::EndpointId,
    SpaceAuthoritySecret,
    SpaceChain,
    ValidatedAddressRecord,
)> {
    let owner_key = iroh::SecretKey::from_bytes(&[0x33; 32]);
    let owner_id = ma2a_core::EndpointId::from(owner_key.public());
    let auth = SpaceAuthoritySecret::from_bytes([0x34; 32]);
    let owner_member = SpaceMemberV1::new(
        owner_id,
        "remote-owner".to_owned(),
        MemberCapabilities::new(true, true),
    )?;
    let joiner_member = SpaceMemberV1::new(
        joiner_id,
        "joiner".to_owned(),
        MemberCapabilities::new(true, true),
    )?;
    let genesis = SpaceGenesisV1::create(
        now_ms,
        auth.public_key(),
        SpaceGenesisOwner::new(owner_member.clone(), SpacePolicyV1::phase_one_default()),
    )?
    .sign(&auth)?;
    let gen0 = SpaceChain::from_genesis(genesis)?;
    let mut members = vec![owner_member, joiner_member];
    members.sort_by_key(SpaceMemberV1::endpoint_id);
    let manifest1 = SpaceManifestV1::new(
        SpaceManifestLink::new(gen0.space_id(), 1, gen0.latest_hash()),
        now_ms + 1,
        SpaceManifestMembership::new(members, Vec::new()),
    )?
    .sign(&auth)?;
    let mut chain = gen0;
    chain.apply(&manifest1)?;
    let auth_view = SpaceAuthorizationView::from_chain(&chain);
    let owner_record = SpaceAddressRecordV1::new(
        AddressRecordScope::new(chain.space_id(), owner_id),
        AddressRecordValidity::new(1, now_ms, now_ms + 600_000)?,
        AddressEndpointDataV1::new(Vec::new())?,
    )
    .sign(&owner_key)?;
    let validated_addr = ValidatedAddressRecord::parse(
        owner_record.canonical_bytes(),
        AddressRecordValidation::new(
            AddressRecordTarget::new(chain.space_id(), owner_id),
            &auth_view,
            now_ms,
        ),
    )?;
    Ok((owner_id, auth, chain, validated_addr))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lookup_version_advances_across_enrollment_and_departure() -> TestResult {
    let state = TempState::new("member")?;
    let backend = StoreBackend::open(&StoreConfig::new(&state.0))?;
    let (sender, receiver) = mpsc::channel(STORE_CAPACITY);
    let thread = tokio::task::spawn_blocking(move || backend.run(receiver));
    let store = StoreClient::new(sender);
    let id = store.initialize().await?;
    let now_ms = 10_000_u64;
    assert_eq!(
        store
            .load_control_lookup(id.endpoint_id, now_ms)
            .await?
            .lookup_version,
        0
    );

    let (owner_id, auth, chain, validated_addr) = build_enrollment_fixture(id.endpoint_id, now_ms)?;
    store
        .persist_enrollment(crate::store::EnrollmentPersistence {
            chain: chain.clone(),
            owner_address: Box::new(validated_addr),
            local_endpoint_id: id.endpoint_id,
        })
        .await?;
    let v_enroll = store
        .load_control_lookup(id.endpoint_id, now_ms)
        .await?
        .lookup_version;
    assert!(v_enroll > 0, "persist_enrollment must bump lookup_version");

    let departed_manifest = SpaceManifestV1::new(
        SpaceManifestLink::new(chain.space_id(), 2, chain.latest_hash()),
        now_ms + 2,
        SpaceManifestMembership::new(
            vec![SpaceMemberV1::new(
                owner_id,
                "remote-owner".to_owned(),
                MemberCapabilities::new(true, true),
            )?],
            vec![SpaceRevocationV1::new(id.endpoint_id)],
        ),
    )?
    .sign(&auth)?;
    let mut departed_chain = chain;
    departed_chain.apply(&departed_manifest)?;
    store
        .persist_departure(departed_chain.clone(), id.endpoint_id)
        .await?;
    let v_dep = store
        .load_control_lookup(id.endpoint_id, now_ms)
        .await?
        .lookup_version;
    assert!(
        v_dep > v_enroll,
        "persist_departure must bump lookup_version"
    );

    store
        .persist_departure(departed_chain, id.endpoint_id)
        .await?;
    assert_eq!(
        store
            .load_control_lookup(id.endpoint_id, now_ms)
            .await?
            .lookup_version,
        v_dep
    );

    store.stop().await?;
    tokio::time::timeout(Duration::from_secs(5), thread).await??;
    Ok(())
}
