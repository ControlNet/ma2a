use ma2a_core::{
    ControlArtifactKind, ControlCursorV1, ControlRequestV1, ControlResponseV1, EndpointId,
    MemberCapabilities, SpaceId, SpaceManifestMembership, SpaceMemberV1,
};
use ma2a_store::{
    OwnedSpaceUpdate, RelayConfiguration, RelayTransportConfiguration, Repository, StoreConfig,
};

use super::{TempState, TestResult};
use crate::{
    actor::relay_lifecycle_test::{NOW_MS, enabled_configuration},
    control_sync,
};

const TEST_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----\n\
MIIBSTCB8KADAgECAhQC5MBKZ9Trm5Lu0sfanwRVCvzQADAKBggqhkjOPQQDAjAU\n\
MRIwEAYDVQQDDAlsb2NhbGhvc3QwIBcNMjAwMTAxMDAwMDAwWhgPMjEyNTAxMDEw\n\
MDAwMDBaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDBZMBMGByqGSM49AgEGCCqGSM49\n\
AwEHA0IABDREpeqcGCVpLxRtGwn78P2SvMGTmiMRCDopLALFJzeI7FnMYfz/Gyw6\n\
sb31wNUz/SUSDkySCuUYiim3zZultZGjHjAcMBoGA1UdEQQTMBGCCWxvY2FsaG9z\n\
dIcEfwAAATAKBggqhkjOPQQDAgNIADBFAiARKM+U7ZI9SpEiQaqCKcRier6IJYwK\n\
1hWFxg+1MokBWgIhAO+0UOJV0JVoEvPd9Wb/PAk938wBtU+tE7qBuppISAq+\n\
-----END CERTIFICATE-----\n";

const TEST_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----\n\
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgAWjxWXi/raqfjSBG\n\
12uPHOOtx0cJrtRo4yZEDATqi5ahRANCAAQ0RKXqnBglaS8UbRsJ+/D9krzBk5oj\n\
EQg6KSwCxSc3iOxZzGH8/xssOrG99cDVM/0lEg5MkgrlGIopt82bpbWR\n\
-----END PRIVATE KEY-----\n";

pub(super) fn write_tls_fixture(
    state: &TempState,
) -> Result<RelayTransportConfiguration, Box<dyn std::error::Error + Send + Sync>> {
    let cert_path = state.0.join("relay.cert.pem");
    let key_path = state.0.join("relay.key.pem");
    std::fs::write(&cert_path, TEST_CERT_PEM)?;
    std::fs::write(&key_path, TEST_KEY_PEM)?;
    ma2a_store::protect_private_file(&key_path, "test private relay key")?;
    Ok(RelayTransportConfiguration::NativeTls {
        certificate_path: cert_path.display().to_string(),
        private_key_path: key_path.display().to_string(),
    })
}

pub(super) fn native_tls_config(
    space: SpaceId,
    address: std::net::SocketAddr,
    transport: RelayTransportConfiguration,
) -> RelayConfiguration {
    let mut desired = enabled_configuration(vec![space]);
    desired.listener_address = Some(address.to_string());
    desired.private_relay_url = Some("https://localhost/".to_owned());
    desired.transport = Some(transport);
    desired
}

pub(super) fn add_peer(config: &StoreConfig, space_id: SpaceId, peer_id: EndpointId) -> TestResult {
    let mut repository = Repository::open(config)?;
    let chain = repository
        .load_space_chain(space_id)?
        .ok_or("Space chain missing")?;
    let mut members = chain.members().to_vec();
    members.push(SpaceMemberV1::new(
        peer_id,
        "peer".to_owned(),
        MemberCapabilities::new(true, false),
    )?);
    members.sort_by_key(SpaceMemberV1::endpoint_id);
    repository.advance_owned_space(&OwnedSpaceUpdate::new(
        space_id,
        u64::try_from(NOW_MS + 1)?,
        SpaceManifestMembership::new(members, Vec::new()),
    ))?;
    Ok(())
}

pub(super) fn respond_has_relay_advertisement(
    config: &StoreConfig,
    (local_id, remote_id, space_id): (EndpointId, EndpointId, SpaceId),
    now_ms: u64,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let mut repository = Repository::open(config)?;
    let space = repository
        .control_spaces_for(local_id)?
        .into_iter()
        .find(|state| state.chain().space_id() == space_id)
        .ok_or("shared Space missing in Store")?;
    let cursor = ControlCursorV1::new(
        space_id,
        space.chain().latest_generation(),
        space.chain().latest_hash(),
    );
    let outcome = control_sync::respond(
        &mut repository,
        &control_sync::ControlExchangeInput {
            local_endpoint_id: local_id,
            remote_endpoint_id: remote_id,
            payload: ControlRequestV1::new(vec![cursor])?.encode()?,
            now_ms,
        },
    )
    .map_err(|failure| failure.to_string())?;
    let response_bytes = outcome.response.map_err(|failure| failure.to_string())?;
    let response = ControlResponseV1::decode(&response_bytes)?;
    Ok(response
        .pages()
        .iter()
        .flat_map(ma2a_core::ControlPageV1::artifacts)
        .any(|artifact| artifact.kind() == ControlArtifactKind::RELAY_ADVERTISEMENT))
}
