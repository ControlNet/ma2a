use std::time::Duration;

use ma2a_core::{
    EndpointId, InviteEntropy, MemberCapabilities, RequestId, SpaceManifestMembership,
    SpaceMemberV1,
};
use ma2a_store::{StoreConfig, StoreError};

use crate::{
    EnrollmentAttempt, EnrollmentCreation, Runtime, RuntimeError, actor::maintenance::FaultPoint,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const NOW_MS: u64 = 10_000;

struct TempState(std::path::PathBuf);

impl TempState {
    fn new(label: &str) -> TestResult<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce)?;
        let path = std::env::temp_dir().join(format!(
            "ma2a-membership-lookup-{label}-{:016x}",
            u64::from_le_bytes(nonce)
        ));
        std::fs::create_dir(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        }
        #[cfg(windows)]
        ma2a_store::protect_private_directory(&path, "test membership lookup state directory")?;
        Ok(Self(path))
    }
}

impl Drop for TempState {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrollment_lookup_failure_retries_via_projection_without_periodic_tick() -> TestResult {
    let owner_dir = TempState::new("enroll-retry-owner")?;
    let cand_dir = TempState::new("enroll-retry-cand")?;
    let owner = Runtime::start(StoreConfig::new(&owner_dir.0)).await?;
    let candidate = Runtime::start(StoreConfig::new(&cand_dir.0)).await?;
    let space = owner
        .handle()
        .create_owned_space("enroll-retry".to_owned())
        .await?;
    let ticket = owner
        .handle()
        .create_enrollment_invite(EnrollmentCreation::new(
            space,
            300_000,
            InviteEntropy::random()?,
        )?)
        .await?;
    let owner_id = owner.handle().status().await?.endpoint_id();
    owner.handle().sync_control().await?;
    let (_owner_gate_entered, owner_gate_release) = owner.handle().arm_control_round_gate();
    let before = candidate.handle().candidate_refresh_attempts();

    candidate.handle().fail_background_once(
        FaultPoint::ControlLookupLoad,
        RuntimeError::from(StoreError::Io(std::io::ErrorKind::Interrupted.into())),
    );
    let err = candidate
        .handle()
        .redeem_enrollment(EnrollmentAttempt::new(
            ticket,
            RequestId::try_from([0x61; 16].as_slice())?,
            "candidate".to_owned(),
        ))
        .await
        .expect_err("injected lookup failure must report committed enrollment error");
    assert!(err.committed_revision().is_some());

    let expected_trigger = crate::control_sync::ControlRoundTrigger::Explicit(
        crate::control_sync::ControlRoundScope::peer(owner_id),
    );
    let retried = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if candidate.handle().candidate_refresh_attempts() > before
                && candidate
                    .handle()
                    .control_schedules()
                    .contains(&expected_trigger)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        retried.is_ok(),
        "enrollment projection did not retry promptly without periodic tick (attempts={}/{before})",
        candidate.handle().candidate_refresh_attempts()
    );

    let synced = tokio::time::timeout(
        Duration::from_secs(5),
        candidate.handle().sync_control_with(owner_id),
    )
    .await;
    assert!(
        matches!(synced, Ok(Ok(_))),
        "sync_control_with failed after enrollment retry: {synced:?}"
    );

    let _ = owner_gate_release.send(());
    owner.shutdown().await?;
    candidate.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn membership_lookup_failure_retries_via_projection_without_periodic_tick() -> TestResult {
    let dir = TempState::new("member-retry")?;
    let config = StoreConfig::new(&dir.0);
    let runtime = Runtime::start(config.clone()).await?;
    let handle = runtime.handle();
    let space = handle.create_owned_space("m-retry".to_owned()).await?;

    let peer_id = EndpointId::from(iroh::SecretKey::from_bytes(&[0x58; 32]).public());
    let local_id = handle.status().await?.endpoint_id();
    let chain = ma2a_store::Repository::open(&config)?
        .load_space_chain(space)?
        .ok_or("missing space chain")?;
    let mut members = chain.members().to_vec();
    members.push(SpaceMemberV1::new(
        peer_id,
        "peer".to_owned(),
        MemberCapabilities::new(true, true),
    )?);
    members.sort_by_key(SpaceMemberV1::endpoint_id);

    handle.fail_background_once(
        FaultPoint::ControlLookupLoad,
        RuntimeError::from(StoreError::Io(std::io::ErrorKind::Interrupted.into())),
    );
    let before = handle.candidate_refresh_attempts();
    let err = handle
        .advance_owned_space(ma2a_store::OwnedSpaceUpdate::new(
            space,
            NOW_MS,
            SpaceManifestMembership::new(members, Vec::new()),
        ))
        .await
        .expect_err("injected lookup failure must surface after commit");
    assert!(err.committed_revision().is_some());

    let converged = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if handle.candidate_refresh_attempts() > before
                && handle
                    .control_schedules()
                    .contains(&crate::control_sync::ControlRoundTrigger::ManifestAdvanced)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        converged.is_ok(),
        "membership projection did not retry promptly without periodic tick (attempts={}/{before}, local={local_id:?})",
        handle.candidate_refresh_attempts()
    );

    runtime.shutdown().await?;
    Ok(())
}
