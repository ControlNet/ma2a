use iroh_tickets::Ticket as _;
use ma2a_core::{
    EndpointId, ProtocolError, RequestId, SignedInviteTicket, SpaceId, default_member_label,
};

use crate::{SpaceDepartureErrorCode, api::ApiError, api::CommandResult};

use super::super::ConnectionContext;
#[path = "space_invite.rs"]
mod invite;
pub(super) use invite::invite;

pub(super) async fn create(
    context: &ConnectionContext,
    name: &str,
) -> Result<CommandResult, ApiError> {
    let committed = context
        .handle
        .create_owned_space_committed(name.to_owned())
        .await
        .map_err(|error| committed_runtime_error(&error))?;
    let space = committed_space(committed.chain())
        .map_err(|error| ApiError::new(error).after_commit(committed.revision()))?;
    Ok(CommandResult::space_created(space).at_revision(committed.revision()))
}

fn committed_space(chain: &ma2a_core::SpaceChain) -> Result<crate::api::SpaceView, ProtocolError> {
    let fallback = crate::api::encode_hex(chain.space_id().as_bytes());
    crate::api::SpaceView::new(
        chain.space_id(),
        chain.genesis().genesis().name().unwrap_or(&fallback),
        u32::try_from(chain.members().len()).map_err(|_| ProtocolError::INTERNAL)?,
    )
    .map_err(|_| ProtocolError::INTERNAL)
}

pub(super) async fn list(context: &ConnectionContext) -> Result<CommandResult, ProtocolError> {
    let snapshot = context
        .handle
        .snapshot()
        .await
        .map_err(|_| ProtocolError::UNAVAILABLE)?;
    CommandResult::spaces(
        snapshot
            .spaces()
            .iter()
            .map(|space| space.to_space_view().map_err(|_| ProtocolError::INTERNAL))
            .collect::<Result<Vec<_>, _>>()?,
    )
    .map(|result| result.at_revision(snapshot.revision()))
    .map_err(|_| ProtocolError::INTERNAL)
}

pub(super) async fn show(
    context: &ConnectionContext,
    space_id: SpaceId,
) -> Result<CommandResult, ProtocolError> {
    let snapshot = context
        .handle
        .snapshot()
        .await
        .map_err(|_| ProtocolError::UNAVAILABLE)?;
    snapshot
        .spaces()
        .iter()
        .find(|space| space.id() == space_id)
        .cloned()
        .and_then(|space| space.to_space_view().ok())
        .map(|space| CommandResult::space(space).at_revision(snapshot.revision()))
        .ok_or(ProtocolError::NOT_FOUND)
}

pub(super) async fn leave(
    context: &ConnectionContext,
    space_id: SpaceId,
    request_id: RequestId,
) -> Result<CommandResult, ApiError> {
    // Identity is read before departure, because afterwards this Runtime is no
    // longer a member and can no longer project the Space it just left. Only the
    // Space's stable identity is carried forward; membership state would be stale.
    let snapshot = context
        .handle
        .snapshot()
        .await
        .map_err(|_| ProtocolError::UNAVAILABLE)?;
    let space = snapshot
        .spaces()
        .iter()
        .find(|space| space.id() == space_id)
        .cloned()
        .ok_or(ProtocolError::NOT_FOUND)?;
    let identity = crate::api::SpaceIdentityView::new(space.space_id(), space.name())
        .map_err(|_| ProtocolError::INTERNAL)?;
    #[cfg(test)]
    crate::departure_actor::leave_test_hook::pause(space_id).await;
    let revision = context
        .handle
        .leave_space(space_id, request_id)
        .await
        .map_err(|error| {
            let result = departure_api_error(&error);
            error
                .committed_revision()
                .map_or(result, |revision| result.after_commit(revision))
        })?;
    Ok(CommandResult::space_left(identity).at_revision(revision))
}

fn departure_api_error(error: &crate::SpaceDepartureError) -> ApiError {
    let code = error.code();
    if code == SpaceDepartureErrorCode::OWNER_CANNOT_LEAVE {
        return ApiError::with_remediation(
            ProtocolError::UNAUTHORIZED,
            "Space owner cannot leave its own Space",
        );
    }
    if code == SpaceDepartureErrorCode::IN_FLIGHT {
        return ApiError::new(ProtocolError::CONFLICT);
    }
    if code == SpaceDepartureErrorCode::BUSY {
        return ApiError::new(ProtocolError::UNAVAILABLE);
    }
    let api = if code == SpaceDepartureErrorCode::NOT_A_MEMBER {
        ApiError::new(ProtocolError::NOT_FOUND)
    } else if code == SpaceDepartureErrorCode::UNREACHABLE {
        ApiError::with_remediation(
            ProtocolError::UNAVAILABLE,
            "departure exchange did not complete; authority outcome is unknown",
        )
    } else if code == SpaceDepartureErrorCode::REJECTED {
        ApiError::new(ProtocolError::CONFLICT)
    } else {
        ApiError::new(ProtocolError::INTERNAL)
    };
    if error.is_no_effect() {
        api
    } else {
        api.indeterminate()
    }
}

pub(super) async fn redeem(
    context: &ConnectionContext,
    request_id: RequestId,
    invitation: &str,
) -> Result<CommandResult, ApiError> {
    let ticket = SignedInviteTicket::decode_string(invitation.trim())
        .map_err(|_| ApiError::invalid_input())?;
    // The joining member is labelled by its own Endpoint identity, never by the
    // Space it is joining and never by a placeholder standing in for a person.
    let local = context
        .handle
        .status()
        .await
        .map_err(|_| ProtocolError::UNAVAILABLE)?
        .endpoint_id();
    let committed = context
        .handle
        .clone()
        .redeem_enrollment(crate::EnrollmentAttempt::new(
            ticket,
            request_id,
            default_member_label(local),
        ))
        .await
        .map_err(|error| {
            let api = ApiError::new(enrollment_protocol_error(&error));
            error.committed_revision().map_or_else(
                || {
                    if error.is_no_effect() {
                        api
                    } else {
                        api.retryable_remote()
                    }
                },
                |revision| api.after_commit(revision),
            )
        })?;
    let space = committed_space(committed.chain())
        .map_err(|error| ApiError::new(error).after_commit(committed.revision()))?;
    Ok(CommandResult::space_redeemed(space).at_revision(committed.revision()))
}

pub(super) async fn revoke(
    context: &ConnectionContext,
    space_id: SpaceId,
    endpoint_id: EndpointId,
) -> Result<CommandResult, ApiError> {
    #[cfg(test)]
    context.mutation_hooks.pause_revoke().await;
    let removed = context
        .handle
        .revoke_owned_space_member(space_id, endpoint_id)
        .await
        .map_err(|error| {
            if error.code() == crate::error::RuntimeErrorCode::SPACE_OWNER_CANNOT_BE_REMOVED {
                ApiError::with_remediation(
                    ProtocolError::UNAUTHORIZED,
                    "Space owner cannot be removed in Phase 1",
                )
            } else {
                authority_error(&error)
            }
        })?;
    let space = committed_space(&removed.chain)
        .map_err(|error| ApiError::new(error).after_commit(removed.revision))?;
    Ok(CommandResult::space_revoked(space).at_revision(removed.revision))
}

fn enrollment_protocol_error(error: &crate::EnrollmentError) -> ProtocolError {
    if error.code() == crate::EnrollmentErrorCode::INVALID_TICKET {
        ProtocolError::INVALID_INPUT
    } else if error.code() == crate::EnrollmentErrorCode::EXPIRED {
        ProtocolError::EXPIRED
    } else if error.code() == crate::EnrollmentErrorCode::CANCELLED {
        ProtocolError::NOT_FOUND
    } else if error.code() == crate::EnrollmentErrorCode::CONFLICT
        || error.code() == crate::EnrollmentErrorCode::SPACE_FULL
        || error.code() == crate::EnrollmentErrorCode::SPACE_HISTORY_FULL
    {
        ProtocolError::CONFLICT
    } else if error.code() == crate::EnrollmentErrorCode::BUSY
        || error.code() == crate::EnrollmentErrorCode::ADDRESS_UNAVAILABLE
        || error.code() == crate::EnrollmentErrorCode::BOOTSTRAP_UNAVAILABLE
    {
        ProtocolError::UNAVAILABLE
    } else {
        ProtocolError::INTERNAL
    }
}

/// Maps a failure of a change signed with a Space's authority.
pub(super) const fn authority_error(error: &crate::RuntimeError) -> ApiError {
    if error.is_space_not_found() {
        ApiError::new(ProtocolError::NOT_FOUND)
    } else if error.is_not_space_owner() {
        ApiError::new(ProtocolError::UNAUTHORIZED)
    } else if error.is_request_refusal() {
        ApiError::new(ProtocolError::CONFLICT)
    } else {
        committed_runtime_error(error)
    }
}

const fn committed_runtime_error(error: &crate::RuntimeError) -> ApiError {
    let api = ApiError::new(ProtocolError::INTERNAL);
    match error.committed_revision() {
        Some(revision) => api.after_commit(revision),
        None if error.is_channel() => api.indeterminate(),
        None => api,
    }
}
