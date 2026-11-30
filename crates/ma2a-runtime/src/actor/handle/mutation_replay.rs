use ma2a_core::RequestId;
use ma2a_store::{
    MutationReplayAdmission, MutationReplayRecord, MutationReplayRequest, MutationReplayState,
};

use super::RuntimeHandle;
use crate::error::RuntimeError;

impl RuntimeHandle {
    pub(crate) async fn mutation_replay(
        &self,
        request_id: RequestId,
    ) -> Result<Option<MutationReplayState>, RuntimeError> {
        self.store.mutation_replay(request_id).await
    }

    pub(crate) async fn admit_mutation_replay(
        &self,
        request: MutationReplayRequest,
        initial_retryable: bool,
    ) -> Result<MutationReplayAdmission, RuntimeError> {
        self.store
            .admit_mutation_replay(request, initial_retryable)
            .await
    }

    pub(crate) async fn abort_mutation_replay(
        &self,
        request_id: RequestId,
    ) -> Result<(), RuntimeError> {
        self.store.abort_mutation_replay(request_id).await
    }

    pub(crate) async fn release_mutation_replay(
        &self,
        request_id: RequestId,
    ) -> Result<(), RuntimeError> {
        self.store.release_mutation_replay(request_id).await
    }

    pub(crate) async fn defer_mutation_replay(
        &self,
        request_id: RequestId,
    ) -> Result<(), RuntimeError> {
        self.store.defer_mutation_replay(request_id).await
    }

    pub(crate) async fn record_mutation_replay(
        &self,
        record: MutationReplayRecord,
    ) -> Result<(), RuntimeError> {
        self.store.record_mutation_replay(record).await
    }
}
