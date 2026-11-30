//! `space_invite`: one invitation, with its ticket written to a file only this account reads.

use iroh_tickets::Ticket as _;
use ma2a_core::ProtocolError;

use super::{authority_error, committed_space};
use crate::api::{ApiError, CommandResult};

use super::super::super::ConnectionContext;
#[path = "invite_file.rs"]
mod invite_file;

pub(in super::super) async fn invite(
    context: &ConnectionContext,
    command: &crate::api::Command,
) -> Result<CommandResult, ApiError> {
    let (space_id, ttl_ms, output_path) =
        command.space_invite().ok_or_else(ApiError::invalid_input)?;
    let entropy = ma2a_core::InviteEntropy::random().map_err(|_| ProtocolError::INTERNAL)?;
    let creation = crate::EnrollmentCreation::new(space_id, ttl_ms, entropy)
        .map_err(|_| ApiError::invalid_input())?;
    // Refused before the invitation is committed, so a bad path never costs a revision, and
    // the same request can run once the path is fixed.
    let output_path = output_path.to_owned();
    let destination =
        tokio::task::spawn_blocking(move || invite_file::Destination::open(&output_path))
            .await
            .unwrap_or(Err(ProtocolError::INTERNAL))?;
    let created = match context
        .handle
        .create_enrollment_invite_committed(creation)
        .await
    {
        Ok(created) => created,
        Err(error) => {
            let _removed = tokio::task::spawn_blocking(move || drop(destination)).await;
            return Err(authority_error(&error));
        }
    };
    let encoded = created.ticket().encode_string().into_bytes();
    let written = tokio::task::spawn_blocking(move || destination.write(&encoded))
        .await
        .unwrap_or(Err(ProtocolError::INTERNAL));
    written.map_err(|error| ApiError::new(error).after_commit(created.revision()))?;
    let space = committed_space(created.chain())
        .map_err(|error| ApiError::new(error).after_commit(created.revision()))?;
    Ok(CommandResult::space_invitation_created(space).at_revision(created.revision()))
}
