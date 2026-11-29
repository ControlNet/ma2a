//! Opportunistic push pages sent in a control request.

use ma2a_core::{ControlArtifactKind, ControlCursorV1, ControlPageV1};
use ma2a_store::ControlSpaceState;

use super::{
    PushContext,
    builder::{PAGE_HEADER_BYTES, PageBuilder, page_bytes},
    is_exportable, is_exportable_record, request_push_budget,
};
use crate::error::{RuntimeError, RuntimeErrorKind};

/// Builds opportunistic push pages for the shared Spaces in one request, in canonical Space order.
///
/// Mirrors [`super::pull_pages`] with rotating redistribution: each Space starts with an equal
/// share of the bytes left after the request's cursors, then bytes left unused by short or empty
/// pages go to pages that still had more to send, starting at `rotation % shared.len()` so
/// repeated rounds do not starve the same trailing Spaces while keeping canonical Space order on
/// the wire. Empty pages are omitted so they take no page headers.
pub(in crate::control_sync) fn push_pages(
    (shared, cursors): (&[&ControlSpaceState], &[ControlCursorV1]),
    context: PushContext,
    rotation: usize,
) -> Result<Vec<ControlPageV1>, RuntimeError> {
    if shared.is_empty() {
        return Ok(Vec::new());
    }
    let available =
        request_push_budget(cursors).map_err(|_| RuntimeError::new(RuntimeErrorKind::Control))?;
    let share =
        available.saturating_sub(PAGE_HEADER_BYTES.saturating_mul(shared.len())) / shared.len();
    let push = |state: &&ControlSpaceState, artifact_budget| {
        build_push_page(state, context, artifact_budget)
    };
    let mut pages = shared
        .iter()
        .map(|state| push(state, share))
        .collect::<Result<Vec<_>, _>>()?;
    let used = pages.iter().map(push_page_cost).sum::<usize>();
    let mut unused = available.saturating_sub(used);
    let start = rotation % shared.len();
    let (head_states, tail_states) = shared.split_at(start);
    let (head_pages, tail_pages) = pages.split_at_mut(start);
    for (state, page) in tail_states
        .iter()
        .zip(tail_pages)
        .chain(head_states.iter().zip(head_pages))
    {
        if !page.has_more() || unused == 0 {
            continue;
        }
        let current_cost = push_page_cost(page);
        let total = current_cost + unused;
        let Some(budget) = total.checked_sub(PAGE_HEADER_BYTES) else {
            continue;
        };
        if budget <= share {
            continue;
        }
        *page = push(state, budget)?;
        unused = total.saturating_sub(push_page_cost(page));
    }
    pages.retain(|page| !page.artifacts().is_empty());
    Ok(pages)
}

fn push_page_cost(page: &ControlPageV1) -> usize {
    if page.artifacts().is_empty() {
        0
    } else {
        PAGE_HEADER_BYTES + page_bytes(page)
    }
}

#[cfg(test)]
pub(in crate::control_sync) fn push_page(
    state: &ControlSpaceState,
    request: super::PushPageRequest,
) -> Result<ControlPageV1, RuntimeError> {
    build_push_page(
        state,
        PushContext {
            local_endpoint_id: request.local_endpoint_id,
            now_ms: request.now_ms,
        },
        request.artifact_budget,
    )
}

fn build_push_page(
    state: &ControlSpaceState,
    context: PushContext,
    artifact_budget: usize,
) -> Result<ControlPageV1, RuntimeError> {
    let mut page = PageBuilder::with_budget(artifact_budget);
    let mut omitted = !page
        .add_contiguous(
            ControlArtifactKind::MANIFEST,
            state
                .chain()
                .manifests()
                .iter()
                .map(ma2a_core::SignedSpaceManifestV1::canonical_bytes),
        )
        .map_err(|_| RuntimeError::new(RuntimeErrorKind::Control))?;
    if omitted {
        // The receiver validates records against the chain this page brings it to; when later
        // manifests did not fit, records wait until the full prefix reaches the current head.
        return ControlPageV1::new(state.chain().space_id(), true, page.artifacts)
            .map_err(|_| RuntimeError::new(RuntimeErrorKind::Control));
    }
    for record in state.address_records() {
        if record.endpoint_id() == context.local_endpoint_id
            && u64::try_from(record.issued_at_ms()).is_ok_and(|issued| issued <= context.now_ms)
            && u64::try_from(record.expires_at_ms()).is_ok_and(|expires| expires > context.now_ms)
            && is_exportable_record(record)
        {
            omitted |= !page.add(ControlArtifactKind::ADDRESS_RECORD, record.signed_record())?;
        }
    }
    for advertisement in state.active_relay_advertisements() {
        if advertisement.provider_endpoint_id() == context.local_endpoint_id
            && state
                .authorization()
                .allows_private_relay_provider(context.local_endpoint_id)
            && u64::try_from(advertisement.issued_at_ms())
                .is_ok_and(|issued| issued <= context.now_ms)
            && u64::try_from(advertisement.expires_at_ms())
                .is_ok_and(|expires| expires > context.now_ms)
            && is_exportable(advertisement)
        {
            omitted |= !page.add(
                ControlArtifactKind::RELAY_ADVERTISEMENT,
                advertisement.signed_advertisement(),
            )?;
        }
    }
    ControlPageV1::new(state.chain().space_id(), omitted, page.artifacts)
        .map_err(|_| RuntimeError::new(RuntimeErrorKind::Control))
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;
    use ma2a_core::{
        AddressRecordScope, AddressRecordValidity, ControlArtifactKind, ControlRequestV1,
        EndpointId, MAX_CONTROL_BATCH_BYTES, SpaceAddressRecordV1, SpaceAuthorizationView,
        SpacePolicyV1,
    };
    use ma2a_store::{
        AddressRecordTarget, AddressRecordValidation, Repository, SpaceCreation, StoreConfig,
        ValidatedAddressRecord,
    };

    use super::{PAGE_HEADER_BYTES, PushContext, page_bytes, push_pages};
    use crate::control_sync::{
        SPACES_PER_REQUEST,
        respond_tests::full_record_data,
        round_tests::{TempState, TestResult, member},
    };

    #[test]
    fn empty_push_pages_are_omitted_and_do_not_consume_header_bytes() -> TestResult {
        // Given: 62 genesis-only Spaces (nothing to push) and 1 Space with a full-sized local
        // address record.
        let state = TempState::new("push-empty-omitted")?;
        let mut repository = Repository::open(&StoreConfig::new(&state.0))?;
        let local = SecretKey::from_bytes(&[0x61; 32]);
        let local_id = EndpointId::from(local.public());
        let local_member = member(local_id, "local")?;
        for _ in 0..(SPACES_PER_REQUEST - 1) {
            repository.create_owned_space(&SpaceCreation::new(
                10,
                local_member.clone(),
                SpacePolicyV1::phase_one_default(),
            ))?;
        }
        let active = repository.create_owned_space(&SpaceCreation::new(
            10,
            local_member,
            SpacePolicyV1::phase_one_default(),
        ))?;
        let (full_data, record_len) = full_record_data(&local)?;
        let signed = SpaceAddressRecordV1::new(
            AddressRecordScope::new(active.space_id(), local_id),
            AddressRecordValidity::new(1, 12, 100)?,
            full_data,
        )
        .sign(&local)?;
        let validated = ValidatedAddressRecord::parse(
            signed.canonical_bytes(),
            AddressRecordValidation::new(
                AddressRecordTarget::new(active.space_id(), local_id),
                &SpaceAuthorizationView::from_chain(active.chain()),
                50,
            ),
        )?;
        repository.advance_validated_address(&validated)?;

        let spaces = repository.control_spaces_for(local_id)?;
        let shared: Vec<_> = spaces.iter().collect();
        let cursors = shared
            .iter()
            .map(|space| space.cursor())
            .collect::<Result<Vec<_>, _>>()?;
        let base_len = ControlRequestV1::new(cursors.clone())?.encode()?.len();

        // When
        let pages = push_pages(
            (&shared, &cursors),
            PushContext {
                local_endpoint_id: local_id,
                now_ms: 50,
            },
            0,
        )?;
        let encoded = ControlRequestV1::new(cursors)?
            .with_push_pages(pages.clone())?
            .encode()?;

        // Then: only the active Space emits a push page, taking one page header instead of 63.
        let [page] = pages.as_slice() else {
            return Err(format!("expected 1 non-empty push page, got {}", pages.len()).into());
        };
        assert_eq!(page.space_id(), active.space_id());
        assert!(!page.has_more());
        let [artifact] = page.artifacts() else {
            return Err(format!("expected 1 artifact, got {}", page.artifacts().len()).into());
        };
        assert_eq!(artifact.kind(), ControlArtifactKind::ADDRESS_RECORD);
        assert_eq!(artifact.signed_bytes().len(), record_len);
        assert!(encoded.len() <= MAX_CONTROL_BATCH_BYTES);
        assert_eq!(
            encoded.len(),
            base_len + PAGE_HEADER_BYTES + page_bytes(page)
        );
        Ok(())
    }
}
