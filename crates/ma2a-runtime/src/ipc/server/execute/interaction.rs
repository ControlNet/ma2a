use ma2a_core::{EchoError, ProtocolError};

use crate::api::{ApiError, Command, CommandResult, ControlSyncView, EchoReplyView};

use super::ConnectionContext;

pub(super) async fn control_sync_status(
    context: &ConnectionContext,
    command: &Command,
) -> Result<CommandResult, ProtocolError> {
    let peer = command
        .control_sync_peer()
        .ok_or(ProtocolError::INVALID_INPUT)?;
    let synchronized = context
        .handle
        .control_sync_status(peer)
        .await
        .map_err(|_| ProtocolError::UNAVAILABLE)?;
    Ok(CommandResult::control_sync_status(
        ControlSyncView::new(if *synchronized.value() {
            vec![peer]
        } else {
            Vec::new()
        })
        .map_err(|_| ProtocolError::INTERNAL)?,
    )
    .at_revision(synchronized.revision()))
}

pub(super) async fn control_sync_trigger(
    context: &ConnectionContext,
    command: &Command,
) -> Result<CommandResult, ApiError> {
    let peer = command
        .control_sync_peer()
        .ok_or(ProtocolError::INVALID_INPUT)?;
    // A targeted waiter succeeds only when this exact round synchronized the peer.
    let revision = context
        .handle
        .sync_control_with(peer)
        .await
        .map_err(|error| {
            if error.is_control_not_dialed() {
                ApiError::new(ProtocolError::UNAVAILABLE)
            } else {
                ApiError::new(ProtocolError::UNAVAILABLE).indeterminate()
            }
        })?;
    let view = ControlSyncView::new(vec![peer])
        .map_err(|_| ApiError::new(ProtocolError::INTERNAL).after_commit(revision))?;
    Ok(CommandResult::control_sync_triggered(view).at_revision(revision))
}

pub(super) async fn echo(
    context: &ConnectionContext,
    command: &Command,
) -> Result<CommandResult, ApiError> {
    use crate::actor::OutboundEchoError::{Failed, NotAdmitted};
    let (request_id, target, payload) = command.echo_call().ok_or(ProtocolError::INVALID_INPUT)?;
    let committed = context
        .handle
        .echo_committed(request_id, target, payload.as_bytes())
        .await
        .map_err(|error| match error {
            // Nothing was sent or audited, so the request ID is free to run again.
            NotAdmitted(error) => ApiError::new(echo_protocol_error(error)),
            Failed(error) => ApiError::new(echo_protocol_error(error)).indeterminate(),
        })?;
    let revision = committed.revision();
    let response = committed.value();
    let echoed = std::str::from_utf8(response.payload())
        .map_err(|_| ApiError::new(ProtocolError::INVALID_INPUT).after_commit(revision))?;
    let view = EchoReplyView::new(
        response.responder_endpoint_id(),
        echoed,
        response.duration_ms(),
    )
    .map_err(|_| ApiError::new(ProtocolError::INTERNAL).after_commit(revision))?;
    Ok(CommandResult::echo(view).at_revision(revision))
}

const fn echo_protocol_error(error: EchoError) -> ProtocolError {
    match error {
        EchoError::VersionMismatch => ProtocolError::VERSION_MISMATCH,
        EchoError::InvalidInput => ProtocolError::INVALID_INPUT,
        EchoError::Unauthorized => ProtocolError::UNAUTHORIZED,
        EchoError::ConcurrencyExceeded => ProtocolError::CONFLICT,
        EchoError::TimedOut | EchoError::Cancelled | EchoError::Unavailable => {
            ProtocolError::UNAVAILABLE
        }
        EchoError::Internal => ProtocolError::INTERNAL,
    }
}
