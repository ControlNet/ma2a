//! Durable replay for side-effecting stream-plane operations.
//!
//! Admission is atomic in the serial Store thread, so streams never queue on an IPC lock.

use ma2a_core::{
    RequestId,
    service::{FrameKind, ServiceError, failed_outcome},
};
use ma2a_store::{
    MutationReplayAdmission, MutationReplayRecord, MutationReplayRequest, MutationReplayState,
};

use crate::{
    RuntimeHandle,
    stream_plane::{InFlightGuard, relay::encoded},
};

use super::super::ConnectionContext;

/// What to do with one side-effecting `open`.
pub(super) enum Admission {
    /// Run the operation; its terminal must settle the reservation.
    Proceed(Reservation),
    /// Answer with this exact frame and contact nobody.
    Answer(Vec<u8>),
}

/// One durably reserved request that must be released or completed.
pub(super) struct Reservation {
    handle: RuntimeHandle,
    request: MutationReplayRequest,
    revision: u64,
    _running: InFlightGuard,
}

impl Reservation {
    /// Releases a request that provably had no effect: a failed dial or a target `reject`.
    pub(super) async fn release(self) {
        let _released = self
            .handle
            .abort_mutation_replay(self.request.request_id())
            .await;
    }

    /// Retains the exact terminal frame the same request receives from now on.
    ///
    /// A terminal beyond the replay bound stays reserved; once nothing runs it, the same
    /// request is answered as unknown, which never invites a second effect.
    pub(super) async fn complete(self, terminal: Vec<u8>) {
        if let Ok(record) = MutationReplayRecord::new(self.request, self.revision, terminal) {
            let _recorded = self.handle.record_mutation_replay(record).await;
        }
    }
}

/// Returns the exact frame of a failed `outcome` whose effect is unknown.
pub(super) fn outcome_unknown() -> Vec<u8> {
    failed_outcome(ServiceError::OutcomeUnknown)
        .map_err(|_| ServiceError::Internal)
        .and_then(|payload| encoded(FrameKind::Outcome, &payload))
        .unwrap_or_default()
}

fn reject(error: ServiceError) -> Admission {
    Admission::Answer(encoded(FrameKind::Reject, &[error.code()]).unwrap_or_default())
}

/// Decides one side-effecting request through atomic Store admission.
pub(super) async fn admit(
    context: &ConnectionContext,
    (request_id, fingerprint): (RequestId, [u8; 32]),
    revision: u64,
) -> Admission {
    // Claim the in-flight marker before Store admission so a concurrent duplicate never
    // mistakes a live reservation for an abandoned crash fence.
    let Some(running) = context.in_flight.begin(request_id) else {
        return match context.handle.mutation_replay(request_id).await {
            Ok(Some(MutationReplayState::Completed(entry)))
                if entry.fingerprint() == fingerprint =>
            {
                Admission::Answer(entry.response().to_vec())
            }
            Ok(Some(MutationReplayState::Completed(_))) => reject(ServiceError::Conflict),
            Ok(Some(
                MutationReplayState::Pending(found) | MutationReplayState::Retryable(found),
            )) if found != fingerprint => reject(ServiceError::Conflict),
            _ => reject(ServiceError::Unavailable),
        };
    };
    let request = MutationReplayRequest::new(request_id, fingerprint);
    match context.handle.admit_mutation_replay(request, false).await {
        Ok(MutationReplayAdmission::Proceed { .. }) => Admission::Proceed(Reservation {
            handle: context.handle.clone(),
            request,
            revision,
            _running: running,
        }),
        Ok(MutationReplayAdmission::Completed(entry)) => {
            Admission::Answer(entry.response().to_vec())
        }
        Ok(MutationReplayAdmission::Pending) => {
            // Reserved by an earlier process that never settled it, or retained only as a
            // fence after its response was evicted: either way the effect is unknown.
            Admission::Answer(outcome_unknown())
        }
        Ok(MutationReplayAdmission::Conflict) => reject(ServiceError::Conflict),
        Ok(_) | Err(_) => reject(ServiceError::Unavailable),
    }
}
