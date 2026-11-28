use std::time::Duration;

use iroh::{Endpoint, RelayMap, RelayMode, RelayUrl, SecretKey, endpoint::presets};
use ma2a_core::{EndpointId, MemberCapabilities, SpaceManifestMembership, SpaceMemberV1};
use ma2a_store::{
    OwnedSpaceUpdate, RelayConfiguration, RelayTransportConfiguration, StoreConfig, StoreError,
};

use crate::{
    Runtime, RuntimeError, actor::maintenance::FaultPoint, control_sync::ControlRoundTrigger,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct TempState(std::path::PathBuf);

impl TempState {
    fn new(label: &str) -> TestResult<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce)?;
        let path = std::env::temp_dir().join(format!(
            "ma2a-relay-admit-{label}-{:016x}",
            u64::from_le_bytes(nonce)
        ));
        std::fs::create_dir(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        }
        #[cfg(windows)]
        ma2a_store::protect_private_directory(&path, "test relay admission state directory")?;
        Ok(Self(path))
    }
}

impl Drop for TempState {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn added_member_gains_private_relay_admission_while_lookup_refresh_is_deferred() -> TestResult
{
    let dir = TempState::new("add-defer")?;
    let provider = Runtime::start(StoreConfig::new(&dir.0)).await?;
    let handle = provider.handle();
    let space = handle.create_owned_space("relay-admit".to_owned()).await?;
    let local_id = handle.status().await?.endpoint_id();

    handle
        .set_relay_configuration(RelayConfiguration {
            public_fallback_enabled: false,
            public_relay_urls: Vec::new(),
            private_provider_enabled: true,
            listener_address: Some("127.0.0.1:0".to_owned()),
            private_relay_url: Some("https://relay.example.invalid/".to_owned()),
            served_spaces: vec![space],
            transport: Some(RelayTransportConfiguration::ExternalTlsTermination),
        })
        .await?;
    let listen_addr = handle
        .relay_status()
        .await?
        .private_listen_addr
        .ok_or("private relay not listening")?;
    let relay_url: RelayUrl = format!("http://{listen_addr}").parse()?;

    let peer_key = SecretKey::from_bytes(&[0x65; 32]);
    let peer_id = EndpointId::from(peer_key.public());
    let caps = MemberCapabilities::new(true, true);
    let mut members = vec![
        SpaceMemberV1::new(local_id, "owner".to_owned(), caps)?,
        SpaceMemberV1::new(peer_id, "peer".to_owned(), caps)?,
    ];
    members.sort_by_key(SpaceMemberV1::endpoint_id);

    // Keep lookup refresh deferred across multiple backoff steps (> 6s) after commit.
    for _ in 0..8 {
        handle.fail_background_once(
            FaultPoint::ControlLookupLoad,
            RuntimeError::from(StoreError::Io(std::io::ErrorKind::Interrupted.into())),
        );
    }
    let before_manifest_rounds = handle
        .control_schedules()
        .iter()
        .filter(|trigger| **trigger == ControlRoundTrigger::ManifestAdvanced)
        .count();

    let err = handle
        .advance_owned_space(OwnedSpaceUpdate::new(
            space,
            u64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_millis(),
            )?,
            SpaceManifestMembership::new(members, Vec::new()),
        ))
        .await
        .expect_err("injected lookup failure must surface after committed advance");
    assert!(err.committed_revision().is_some());

    // Even while lookup refresh is still deferred in backoff, private relay admission
    // must already be reconciled from the committed membership.
    let admitted_probe = Endpoint::builder(presets::Minimal)
        .secret_key(peer_key)
        .relay_mode(RelayMode::Custom(RelayMap::from(relay_url)))
        .clear_address_lookup()
        .bind()
        .await?;
    let admitted = tokio::time::timeout(Duration::from_secs(5), admitted_probe.online()).await;
    assert!(
        admitted.is_ok(),
        "newly admitted peer could not connect to Private Relay while lookup refresh was deferred: {admitted:?}"
    );
    let still_deferred_rounds = handle
        .control_schedules()
        .iter()
        .filter(|trigger| **trigger == ControlRoundTrigger::ManifestAdvanced)
        .count();
    assert_eq!(
        still_deferred_rounds, before_manifest_rounds,
        "test requires relay admission to succeed before lookup retries finish"
    );

    // Once transient lookup failures clear, bounded projection retry converges
    // without waiting for the 60-89s periodic maintenance tick.
    let converged = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let count = handle
                .control_schedules()
                .iter()
                .filter(|trigger| **trigger == ControlRoundTrigger::ManifestAdvanced)
                .count();
            if count > before_manifest_rounds {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        converged.is_ok(),
        "membership projection did not converge via bounded retry"
    );

    admitted_probe.close().await;
    provider.shutdown().await?;
    Ok(())
}
