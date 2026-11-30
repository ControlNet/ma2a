use super::{AddressPublicationResult, RelayPublicationResult, StoreBackend};
use crate::error::{RuntimeError, RuntimeErrorKind};

pub(super) fn authorize(
    repository: &ma2a_store::Repository,
    input: &crate::control_sync::ControlAuthorizationInput,
    reply: tokio::sync::oneshot::Sender<Result<(), crate::control_sync::ControlFailure>>,
) {
    let result = crate::control_sync::authorize(repository, input);
    let _unsent = reply.send(result);
}

impl StoreBackend {
    pub(super) const fn bump_lookup_version(&mut self) {
        self.lookup_version = self.lookup_version.saturating_add(1);
    }

    pub(super) fn load_control_lookup(
        &self,
        local_endpoint_id: ma2a_core::EndpointId,
        now_ms: u64,
    ) -> Result<crate::control_sync::ControlLookupState, RuntimeError> {
        let mut state =
            crate::control_sync::load_lookup(&self.repository, local_endpoint_id, now_ms)?;
        state.lookup_version = self.lookup_version;
        Ok(state)
    }

    pub(super) fn prepare_control_round(
        &self,
        input: &crate::control_sync::ControlRoundRequest,
    ) -> Result<crate::control_sync::PreparedControlRound, RuntimeError> {
        let peers = crate::control_sync::prepare_round(&self.repository, input)?;
        Ok(crate::control_sync::PreparedControlRound {
            peers,
            lookup_version: self.lookup_version,
        })
    }

    pub(super) fn respond_control(
        &mut self,
        input: &crate::control_sync::ControlExchangeInput,
        reply: tokio::sync::oneshot::Sender<
            Result<crate::control_sync::ControlRespondOutcome, crate::control_sync::ControlFailure>,
        >,
    ) {
        let result = crate::control_sync::respond(&mut self.repository, input);
        if let Ok(outcome) = &result
            && (outcome.changes.manifest || outcome.changes.address)
        {
            self.bump_lookup_version();
        }
        let _unsent = reply.send(result);
    }

    pub(super) fn apply_control(
        &mut self,
        (input, requested): &(
            crate::control_sync::ControlExchangeInput,
            Vec<ma2a_core::SpaceId>,
        ),
        reply: tokio::sync::oneshot::Sender<
            Result<crate::control_sync::ControlApplyOutcome, crate::control_sync::ControlFailure>,
        >,
    ) {
        let result = crate::control_sync::apply_response(&mut self.repository, input, requested);
        if let Ok(outcome) = &result
            && (outcome.changes.manifest || outcome.changes.address)
        {
            self.bump_lookup_version();
        }
        let _unsent = reply.send(result);
    }
}

impl StoreBackend {
    pub(super) fn reconcile_relay_activity(
        &mut self,
        local_endpoint_id: ma2a_core::EndpointId,
        active_spaces: &[ma2a_core::SpaceId],
    ) -> Result<(u64, bool), RuntimeError> {
        self.repository
            .reconcile_private_relay_activity(local_endpoint_id, active_spaces)
            .map_err(Into::into)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "publication inputs map directly to the signed record"
    )]
    pub(super) fn publish_address(
        &mut self,
        publisher: &ma2a_net::AddressPublisher,
        local_endpoint_id: ma2a_core::EndpointId,
        now_ms: u64,
    ) -> Result<AddressPublicationResult, RuntimeError> {
        let states = self.repository.control_spaces_for(local_endpoint_id)?;
        let mut advanced = false;
        let mut clock_behind = false;
        for state in states {
            let authorization = state.authorization();
            let request = ma2a_net::AddressPublishRequest::new(&authorization, now_ms);
            match publisher.publish(&mut self.repository, request) {
                Ok(record) => advanced |= record.is_some(),
                Err(ma2a_net::AddressPublisherError::ClockRollback) => clock_behind = true,
                Err(error) => return Err(RuntimeError::from(error)),
            }
        }
        Ok(AddressPublicationResult {
            revision: self.repository.revision()?,
            advanced,
            clock_behind,
        })
    }

    pub(super) fn publish_relay_advertisements(
        &mut self,
        (publisher, local_endpoint_id): (
            &ma2a_net::PrivateRelayAdvertisementPublisher,
            ma2a_core::EndpointId,
        ),
        ((issued_at_ms, expires_at_ms), skip_spaces): (
            (u64, u64),
            &std::collections::BTreeSet<ma2a_core::SpaceId>,
        ),
    ) -> Result<RelayPublicationResult, RuntimeError> {
        let authorizations = self
            .repository
            .control_spaces_for(local_endpoint_id)?
            .iter()
            .map(ma2a_store::ControlSpaceState::authorization)
            .collect::<Vec<_>>();
        let request = ma2a_net::AdvertisementPublicationRequest::new(
            &authorizations,
            issued_at_ms,
            expires_at_ms,
        )
        .skipping_current(skip_spaces);
        let (advertisements, active_spaces, clock_behind) = publisher
            .advertisement_batch(&mut self.repository, request)
            .map_err(RuntimeError::from)?;
        let validated = advertisements
            .iter()
            .map(|advertisement| {
                let authorization = authorizations
                    .iter()
                    .find(|authorization| {
                        authorization.space_id() == advertisement.advertisement().space_id()
                    })
                    .ok_or_else(|| RuntimeError::new(RuntimeErrorKind::Control))?;
                ma2a_store::ValidatedRelayAdvertisement::parse(
                    advertisement.canonical_bytes(),
                    authorization,
                    issued_at_ms,
                )
                .map_err(|_| RuntimeError::new(RuntimeErrorKind::Control))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (revision, changed) = self
            .repository
            .commit_private_relay_publication(local_endpoint_id, (&validated, &active_spaces))?;
        let published_spaces = advertisements
            .iter()
            .map(|advertisement| advertisement.advertisement().space_id())
            .collect::<Vec<_>>();
        Ok(RelayPublicationResult {
            revision,
            changed,
            clock_behind,
            issued_at_ms,
            expires_at_ms,
            published_spaces,
        })
    }
}

#[cfg(test)]
#[path = "lookup_version_member_tests.rs"]
mod lookup_version_member_tests;
#[cfg(test)]
#[path = "lookup_version_tests.rs"]
mod lookup_version_tests;
