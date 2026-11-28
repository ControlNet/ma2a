use std::{path::PathBuf, time::Duration};

use ma2a_core::{
    EndpointId, InviteEntropy, InviteValidity, MemberCapabilities, RequestId, SpaceId,
    SpaceManifestMembership, SpaceMemberV1, SpacePolicyV1,
};
use ma2a_net::EndpointSecret;
use ma2a_store::{
    AuthorizedEnrollmentRedemption, EnrollmentOutcome, EnrollmentRedemption, OwnedSpaceUpdate,
    SpaceCreation, StoreConfig,
};
use tokio::sync::mpsc;

use crate::{
    enrollment::IssuedEnrollmentCreation,
    store::{OwnedMemberRevocation, STORE_CAPACITY, StoreBackend, StoreClient},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct TempState(PathBuf);

impl TempState {
    fn new(label: &str) -> TestResult<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce)?;
        let path = std::env::temp_dir().join(format!(
            "ma2a-store-lookup-{label}-{:016x}",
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

async fn lookup_ver(store: &StoreClient, local_id: EndpointId, now_ms: u64) -> TestResult<u64> {
    Ok(store
        .load_control_lookup(local_id, now_ms)
        .await?
        .lookup_version)
}

async fn check_grant_and_revoke(
    (store, space_id): (&StoreClient, SpaceId),
    (local_id, peer_id): (EndpointId, EndpointId),
    (now_ms, mut last_ver): (u64, u64),
) -> TestResult<u64> {
    let unchanged = store
        .grant_owned_space_member(crate::store::OwnedMemberGrant {
            space_id,
            endpoint_id: peer_id,
            services: [false; 8],
            issued_at_ms: now_ms + 2,
            local_endpoint_id: local_id,
        })
        .await?
        .map_err(|r| format!("{r:?}"))?;
    assert!(!unchanged.advanced);
    assert_eq!(lookup_ver(store, local_id, now_ms).await?, last_ver);

    let granted = store
        .grant_owned_space_member(crate::store::OwnedMemberGrant {
            space_id,
            endpoint_id: peer_id,
            services: [true, false, false, false, false, false, false, false],
            issued_at_ms: now_ms + 3,
            local_endpoint_id: local_id,
        })
        .await?
        .map_err(|r| format!("{r:?}"))?;
    assert!(granted.advanced);
    let v = lookup_ver(store, local_id, now_ms).await?;
    assert!(
        v > last_ver,
        "grant_owned_space_member must bump lookup_version"
    );
    last_ver = v;

    let req_id = RequestId::try_from([0x41; 16].as_slice())?;
    let removed = store
        .revoke_owned_space_member(OwnedMemberRevocation {
            space_id,
            endpoint_id: peer_id,
            issued_at_ms: now_ms + 4,
            local_endpoint_id: local_id,
            request_id: Some(req_id),
        })
        .await?;
    assert!(!removed.replayed);
    let v = lookup_ver(store, local_id, now_ms).await?;
    assert!(
        v > last_ver,
        "revoke_owned_space_member must bump lookup_version"
    );
    last_ver = v;

    let replayed = store
        .revoke_owned_space_member(OwnedMemberRevocation {
            space_id,
            endpoint_id: peer_id,
            issued_at_ms: now_ms + 5,
            local_endpoint_id: local_id,
            request_id: Some(req_id),
        })
        .await?;
    assert!(replayed.replayed);
    assert_eq!(lookup_ver(store, local_id, now_ms).await?, last_ver);
    Ok(last_ver)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lookup_version_advances_across_owner_mutations() -> TestResult {
    let state = TempState::new("owner")?;
    let backend = StoreBackend::open(&StoreConfig::new(&state.0))?;
    let (sender, receiver) = mpsc::channel(STORE_CAPACITY);
    let thread = tokio::task::spawn_blocking(move || backend.run(receiver));
    let store = StoreClient::new(sender);
    let identity = store.initialize().await?;
    let local_id = identity.endpoint_id;
    let now_ms = 10_000_u64;

    let mut last_ver = lookup_ver(&store, local_id, now_ms).await?;
    assert_eq!(last_ver, 0);

    let owner_member = SpaceMemberV1::new(
        local_id,
        "owner".to_owned(),
        MemberCapabilities::new(true, true),
    )?;
    let created = store
        .create_owned_space(SpaceCreation::new(
            now_ms,
            owner_member.clone(),
            SpacePolicyV1::phase_one_default(),
        ))
        .await?;
    let v = lookup_ver(&store, local_id, now_ms).await?;
    assert!(v > last_ver, "CreateOwnedSpace must bump lookup_version");
    last_ver = v;

    let peer_id = EndpointSecret::parse(&[0x31; 32])?.endpoint_id();
    let peer_member = SpaceMemberV1::new(
        peer_id,
        "peer".to_owned(),
        MemberCapabilities::new(true, true),
    )?;
    let mut members = vec![owner_member, peer_member];
    members.sort_by_key(SpaceMemberV1::endpoint_id);
    store
        .advance_owned_space(
            OwnedSpaceUpdate::new(
                created.space_id(),
                now_ms + 1,
                SpaceManifestMembership::new(members, Vec::new()),
            ),
            local_id,
        )
        .await?;
    let v = lookup_ver(&store, local_id, now_ms).await?;
    assert!(v > last_ver, "advance_owned_space must bump lookup_version");

    last_ver = check_grant_and_revoke(
        (&store, created.space_id()),
        (local_id, peer_id),
        (now_ms, v),
    )
    .await?;

    let invite = store
        .create_enrollment_invite(
            IssuedEnrollmentCreation {
                space_id: created.space_id(),
                validity: InviteValidity::for_lifetime(now_ms, 60_000)?,
                entropy: InviteEntropy::random()?,
            },
            local_id,
            iroh::EndpointAddr::from(local_id.to_public_key()?),
        )
        .await?;
    let candidate_id = EndpointSecret::parse(&[0x32; 32])?.endpoint_id();
    let redeemed = store
        .redeem_enrollment(AuthorizedEnrollmentRedemption::new(
            invite.ticket().clone(),
            EnrollmentRedemption {
                endpoint_id: candidate_id,
                request_id: RequestId::try_from([0x42; 16].as_slice())?,
                display_name: "cand".to_owned(),
            },
            i64::try_from(now_ms + 6)?,
        ))
        .await?;
    assert!(matches!(redeemed, EnrollmentOutcome::Redeemed { .. }));
    let v = lookup_ver(&store, local_id, now_ms).await?;
    assert!(v > last_ver, "RedeemEnrollment must bump lookup_version");

    store.stop().await?;
    tokio::time::timeout(Duration::from_secs(5), thread).await??;
    Ok(())
}
