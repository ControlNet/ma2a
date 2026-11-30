use ma2a_core::{
    ControlArtifactKind, ControlCursorV1, ControlRequestV1, ControlResponseV1, EndpointId,
    MemberCapabilities, SpaceId, SpaceManifestMembership, SpaceMemberV1,
};
use ma2a_store::{OwnedSpaceUpdate, Repository, StoreConfig};

use super::TestResult;
use crate::{actor::relay_lifecycle_test::NOW_MS, control_sync};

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
