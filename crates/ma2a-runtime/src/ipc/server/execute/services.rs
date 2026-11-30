//! Service grants, local exposure, and operation status.

use ma2a_core::{Capability, ProtocolError};
use ma2a_services::OperationEnd;
use ma2a_store::{ExposureRecord, FileRootExposure, LocalExposure, StoreError};

use crate::{
    api::{
        ApiError, Command, CommandResult, ExposureSpec, OperationEndView, OperationIdentity,
        OperationRecordView, OperationsView, SpaceMemberView,
    },
    store::{ExposeError, GrantRefusal, SERVICE_CAPABILITIES, exposure_view},
    stream_host::operations::{Direction, OperationKey, OperationRecord},
};

use super::super::ConnectionContext;

pub(super) async fn grant(
    context: &ConnectionContext,
    command: &Command,
) -> Result<CommandResult, ApiError> {
    let (member, services) = command.space_grant().ok_or_else(ApiError::invalid_input)?;
    let granted = context
        .handle
        .grant_owned_space_member(member, services)
        .await
        .map_err(|error| super::space::authority_error(&error))?
        .map_err(|refusal| match refusal {
            GrantRefusal::NotFound => ApiError::new(ProtocolError::NOT_FOUND),
            GrantRefusal::NotOwner => ApiError::with_remediation(
                ProtocolError::UNAUTHORIZED,
                "only the Space owner can change member grants",
            ),
        })?;
    let capabilities = granted.member.capabilities();
    let view = SpaceMemberView::new(
        granted.member.endpoint_id(),
        granted.member.label(),
        capabilities.allows(Capability::ECHO),
        capabilities.allows(Capability::PRIVATE_RELAY_PROVIDER),
    )
    .map_err(|error| error.after_commit(granted.revision))?
    .with_services(SERVICE_CAPABILITIES.map(|capability| capabilities.allows(capability)));
    Ok(CommandResult::space_granted(view).at_revision(granted.revision))
}

pub(super) async fn expose(
    context: &ConnectionContext,
    command: &Command,
) -> Result<CommandResult, ApiError> {
    let (space_id, spec) = command
        .service_exposure()
        .ok_or_else(ApiError::invalid_input)?;
    let exposure = local_exposure(spec).await?;
    let committed = context
        .handle
        .expose_service(space_id, exposure.clone())
        .await
        .map_err(|error| runtime_error(&error))?
        .map_err(|error| match error {
            ExposeError::Store(StoreError::SpaceNotFound) => ApiError::new(ProtocolError::NOT_FOUND),
            ExposeError::Store(StoreError::Protocol(ProtocolError::CONFLICT)) => {
                ApiError::with_remediation(
                    ProtocolError::CONFLICT,
                    "this root name already names a different directory",
                )
            }
            ExposeError::TooManyExposures => ApiError::with_remediation(
                ProtocolError::INVALID_INPUT,
                "at most 256 exposures; remove one first",
            ),
            ExposeError::ResponseTooLarge => ApiError::with_remediation(
                ProtocolError::INVALID_INPUT,
                "the exposure list would exceed one response; remove an exposure or use a shorter path",
            ),
            ExposeError::InvalidView => ApiError::invalid_input(),
            ExposeError::Store(_) => ApiError::new(ProtocolError::INTERNAL),
        })?;
    let view = exposure_view(space_id, &exposure)
        .map_err(|error| error.after_commit(committed.revision()))?;
    Ok(CommandResult::service_exposed(view).at_revision(committed.revision()))
}

pub(super) async fn unexpose(
    context: &ConnectionContext,
    command: &Command,
) -> Result<CommandResult, ApiError> {
    let (space_id, spec) = command
        .service_exposure()
        .ok_or_else(ApiError::invalid_input)?;
    let committed = context
        .handle
        .unexpose_service(space_id, spec.clone())
        .await
        .map_err(|error| runtime_error(&error))?
        .map_err(|_| ApiError::new(ProtocolError::INTERNAL))?;
    let revision = committed.revision();
    let exposure = committed
        .into_value()
        .ok_or_else(|| ApiError::new(ProtocolError::NOT_FOUND))?;
    let view = exposure_view(space_id, &exposure).map_err(|error| error.after_commit(revision))?;
    Ok(CommandResult::service_unexposed(view).at_revision(revision))
}

pub(super) async fn list(context: &ConnectionContext) -> Result<CommandResult, ApiError> {
    let committed = context
        .handle
        .service_exposures()
        .await
        .map_err(|_| ApiError::new(ProtocolError::UNAVAILABLE))?;
    let revision = committed.revision();
    let views = committed
        .into_value()
        .iter()
        .map(
            |ExposureRecord {
                 space_id, exposure, ..
             }| exposure_view(*space_id, exposure),
        )
        .collect::<Result<Vec<_>, _>>()?;
    Ok(CommandResult::service_exposures(views).at_revision(revision))
}

pub(super) fn operations(context: &ConnectionContext) -> CommandResult {
    let snapshot = context.handle.operations().snapshot();
    let active = snapshot
        .active
        .iter()
        .map(|(operation, elapsed_ms)| (identity(&operation.key), *elapsed_ms))
        .collect();
    let recent = snapshot.recent.iter().map(record_view).collect();
    CommandResult::operations(OperationsView::new(active, recent))
}

fn identity(key: &OperationKey) -> OperationIdentity {
    OperationIdentity::new(
        key.request_id,
        key.peer,
        (
            key.kind,
            key.operation,
            key.direction == Direction::Outbound,
        ),
    )
}

fn record_view(record: &OperationRecord) -> OperationRecordView {
    let end = match record.end {
        OperationEnd::Completed => OperationEndView::completed(),
        OperationEnd::Rejected(error) => OperationEndView::rejected(error),
        OperationEnd::Failed(error) => OperationEndView::failed(error),
    };
    OperationRecordView::new(
        identity(&record.key),
        end,
        (record.bytes_in, record.bytes_out),
    )
    .with_duration_ms(record.duration_ms)
}

/// Resolves a requested exposure; an exported root must be an existing absolute directory
/// and is stored canonicalized, so one root name always names exactly one directory.
async fn local_exposure(spec: &ExposureSpec) -> Result<LocalExposure, ApiError> {
    let refused = ApiError::invalid_input;
    Ok(match spec {
        ExposureSpec::FilesRoot {
            root,
            local: Some((path, access)),
        } => {
            let path = std::path::Path::new(path.as_str());
            if !path.is_absolute() {
                return Err(ApiError::with_remediation(
                    ProtocolError::INVALID_INPUT,
                    "an exported root must be an absolute directory path",
                ));
            }
            let canonical = tokio::fs::canonicalize(path).await.map_err(|_| {
                ApiError::with_remediation(
                    ProtocolError::NOT_FOUND,
                    "the directory to export does not exist",
                )
            })?;
            let metadata = tokio::fs::metadata(&canonical)
                .await
                .map_err(|_| refused())?;
            if !metadata.is_dir() {
                return Err(refused());
            }
            let canonical = canonical
                .into_os_string()
                .into_string()
                .map_err(|_| refused())?;
            LocalExposure::FilesRoot(FileRootExposure::new(root.clone(), canonical, *access))
        }
        ExposureSpec::FilesRoot { local: None, .. } => return Err(refused()),
        ExposureSpec::Exec => LocalExposure::Exec,
        ExposureSpec::Shell => LocalExposure::Shell,
        ExposureSpec::Process => LocalExposure::Process,
        ExposureSpec::Agent(agent) => LocalExposure::Agent(agent.clone()),
        ExposureSpec::Service(service) => LocalExposure::Service(service.clone()),
        ExposureSpec::Proxy(rule) => LocalExposure::Proxy(rule.clone()),
    })
}

const fn runtime_error(error: &crate::RuntimeError) -> ApiError {
    let api = ApiError::new(ProtocolError::INTERNAL);
    match error.committed_revision() {
        Some(revision) => api.after_commit(revision),
        None if error.is_channel() => api.indeterminate(),
        None => api,
    }
}
