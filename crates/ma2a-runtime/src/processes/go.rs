//! Single pre-`go` authorization check and abort-on-withdrawal dispatch.

use ma2a_core::{
    EndpointId,
    service::{ProcessId, ProcessReason, ServiceError},
};
use ma2a_services::supervisor::{Channel, SupervisorRequest, SupervisorStatus};

use super::{ProcessManager, follow::request, maintain::WITHDRAWN_GRACE_MS};

/// Outcome of deciding and dispatching `go` on an authenticated supervisor channel.
pub(super) enum GoDispatch {
    /// `go` was sent and the supervisor reported this status.
    Reported(SupervisorStatus),
    /// Authorization was withdrawn before `go`; the supervisor was aborted or terminated.
    Aborted,
    /// Authorization was withdrawn, and settling the abort failed transiently.
    AbortFailed(ServiceError),
    /// The authorization check or `go` transport failed transiently; retry without starting.
    Deferred(ServiceError),
}

impl ProcessManager {
    /// Checks remote authorization once right before `go`, then sends `go` or aborts.
    pub(super) async fn dispatch_go(
        &self,
        (id, creator): (ProcessId, EndpointId),
        channel: Channel,
    ) -> GoDispatch {
        match self.authorize_remote(creator).await {
            Ok(()) => match request(channel, SupervisorRequest::Go).await {
                Ok(reported) => GoDispatch::Reported(reported),
                Err(error) => GoDispatch::Deferred(error),
            },
            Err(ServiceError::Unauthorized) => self.abort_unauthorized(id, channel).await,
            Err(error) => GoDispatch::Deferred(error),
        }
    }

    async fn abort_unauthorized(&self, id: ProcessId, channel: Channel) -> GoDispatch {
        match request(channel, SupervisorRequest::Abort).await {
            Ok(reported) => match self.apply(id, reported).await {
                Ok(_) => GoDispatch::Aborted,
                Err(error) => GoDispatch::AbortFailed(error),
            },
            Err(ServiceError::ProcessActive) => {
                // A previous boot already sent `go` and authorization is withdrawn; terminate.
                match self
                    .terminate(
                        (None, id),
                        (WITHDRAWN_GRACE_MS, ProcessReason::Unauthorized),
                    )
                    .await
                {
                    Ok(_) => GoDispatch::Aborted,
                    Err(error) => GoDispatch::AbortFailed(error),
                }
            }
            // Do not pass supervisor-side `Unauthorized` back to `follower`'s proof-loss arm.
            Err(ServiceError::Unauthorized) => GoDispatch::AbortFailed(ServiceError::Unavailable),
            Err(error) => GoDispatch::AbortFailed(error),
        }
    }
}
