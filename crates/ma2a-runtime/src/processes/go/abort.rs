//! Persisted and in-memory abort coordination for `starting` Processes.

use ma2a_core::{
    EndpointId, ProtocolError,
    service::{ProcessId, ProcessReason, ServiceError},
};
use ma2a_services::supervisor::{Channel, SupervisorRequest};
use ma2a_store::{ProcessRecord, StoreError};

use super::{AbortCause, GoDispatch};
use crate::processes::{ProcessManager, follow::request, maintain::WITHDRAWN_GRACE_MS};

/// Outcome of settling a `starting` Process abort.
pub(in crate::processes) enum AbortOutcome {
    Aborted,
    StillAuthorizedActive,
}

impl ProcessManager {
    pub(in crate::processes) fn record_aborted_starting(&self, id: ProcessId, cause: AbortCause) {
        let mut coordination = self.coordination();
        coordination
            .aborted_starting
            .entry(id)
            .and_modify(|existing| {
                if cause == AbortCause::Unauthorized {
                    *existing = AbortCause::Unauthorized;
                }
            })
            .or_insert(cause);
    }

    pub(in crate::processes) fn starting_abort_cause(
        &self,
        record: &ProcessRecord,
    ) -> Option<AbortCause> {
        match (
            record.starting_abort,
            self.aborted_starting_cause(record.id),
        ) {
            (Some(AbortCause::Unauthorized), _) | (_, Some(AbortCause::Unauthorized)) => {
                Some(AbortCause::Unauthorized)
            }
            (Some(AbortCause::Expired), _) | (_, Some(AbortCause::Expired)) => {
                Some(AbortCause::Expired)
            }
            (None, None) => None,
        }
    }

    pub(in crate::processes) async fn persist_aborted_starting(
        &self,
        id: ProcessId,
        cause: AbortCause,
    ) -> Result<(), ServiceError> {
        let result = self
            .store()
            .processes(move |repository| repository.record_process_starting_abort(id, cause))
            .await?;
        match result {
            Ok(_) => Ok(()),
            Err(StoreError::Protocol(ProtocolError::NOT_FOUND)) => {
                self.clear_process_coordination(id);
                Err(ServiceError::UnknownProcess)
            }
            Err(_) => Err(ServiceError::Unavailable),
        }
    }

    /// Clears a persisted and in-memory `Expired` abort intent; returns `false` if the row was
    /// concurrently upgraded to `Unauthorized`.
    async fn clear_expired_abort(&self, id: ProcessId) -> Result<bool, ServiceError> {
        let result = self
            .store()
            .processes(move |repository| repository.clear_process_starting_expired_abort(id))
            .await?;
        let record = match result {
            Ok(committed) => committed.into_value(),
            Err(StoreError::Protocol(ProtocolError::NOT_FOUND)) => {
                self.clear_process_coordination(id);
                return Err(ServiceError::UnknownProcess);
            }
            Err(_) => return Err(ServiceError::Unavailable),
        };
        if record.starting_abort == Some(AbortCause::Unauthorized) {
            self.record_aborted_starting(id, AbortCause::Unauthorized);
            return Ok(false);
        }
        {
            let mut coordination = self.coordination();
            if coordination.aborted_starting.get(&id) == Some(&AbortCause::Expired) {
                coordination.aborted_starting.remove(&id);
            }
        }
        Ok(true)
    }

    pub(in crate::processes) fn aborted_starting_cause(&self, id: ProcessId) -> Option<AbortCause> {
        self.coordination().aborted_starting.get(&id).copied()
    }

    pub(in crate::processes) fn clear_process_coordination(&self, id: ProcessId) {
        let mut coordination = self.coordination();
        coordination.terminating.remove(&id);
        coordination.aborted_starting.remove(&id);
    }

    pub(super) async fn abort_starting(
        &self,
        ((id, creator), cause): ((ProcessId, EndpointId), AbortCause),
        channel: Channel,
    ) -> GoDispatch {
        self.record_aborted_starting(id, cause);
        let _persisted = self.persist_aborted_starting(id, cause).await;
        self.settle_starting_abort_dispatch(((id, creator), cause), channel)
            .await
    }

    pub(super) async fn settle_starting_abort_dispatch(
        &self,
        ((id, creator), cause): ((ProcessId, EndpointId), AbortCause),
        channel: Channel,
    ) -> GoDispatch {
        match self
            .settle_starting_abort(((id, creator), cause), channel)
            .await
        {
            Ok(AbortOutcome::Aborted) => GoDispatch::Aborted,
            Ok(AbortOutcome::StillAuthorizedActive) => {
                GoDispatch::Deferred(ServiceError::Unavailable)
            }
            Err(error) => GoDispatch::AbortFailed(error),
        }
    }

    pub(in crate::processes) async fn settle_starting_abort(
        &self,
        ((id, creator), cause): ((ProcessId, EndpointId), AbortCause),
        channel: Channel,
    ) -> Result<AbortOutcome, ServiceError> {
        match request(channel, SupervisorRequest::Abort).await {
            Ok(reported) => self
                .apply(id, reported)
                .await
                .map(|_| AbortOutcome::Aborted),
            Err(ServiceError::ProcessActive) => {
                if cause == AbortCause::Expired {
                    match self.authorize_remote(creator).await {
                        Ok(()) => {
                            if self.clear_expired_abort(id).await? {
                                return Ok(AbortOutcome::StillAuthorizedActive);
                            }
                        }
                        Err(ServiceError::Unauthorized) => {
                            self.record_aborted_starting(id, AbortCause::Unauthorized);
                            let _persisted = self
                                .persist_aborted_starting(id, AbortCause::Unauthorized)
                                .await;
                        }
                        Err(error) => return Err(error),
                    }
                }
                // A previous boot already sent `go` and authorization is withdrawn; terminate.
                self.terminate(
                    (None, id),
                    (WITHDRAWN_GRACE_MS, ProcessReason::Unauthorized),
                )
                .await
                .map(|_| AbortOutcome::Aborted)
            }
            // Do not pass supervisor-side `Unauthorized` back to `follower`'s proof-loss arm.
            Err(ServiceError::Unauthorized) => Err(ServiceError::Unavailable),
            Err(error) => Err(error),
        }
    }
}
