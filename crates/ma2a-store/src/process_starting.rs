//! Durable abort intent for `starting` Processes.

use ma2a_core::{
    ProtocolError,
    service::{ProcessId, ProcessState},
};
use rusqlite::params;

use crate::{
    Committed, Repository, StoreError,
    process_rows::{ProcessRecord, ProcessStartingAbort, starting_abort_code},
    processes::load,
    repository::increment_revision,
};

impl Repository {
    /// Persists an abort decision on a `starting` Process; `Unauthorized` dominates `Expired`.
    ///
    /// # Errors
    /// Returns `Protocol(NOT_FOUND)` for an unknown Process or [`StoreError`] on storage failure.
    pub fn record_process_starting_abort(
        &mut self,
        id: ProcessId,
        abort: ProcessStartingAbort,
    ) -> Result<Committed<ProcessRecord>, StoreError> {
        let transaction = self.immediate()?;
        let current =
            load(&transaction, id)?.ok_or(StoreError::Protocol(ProtocolError::NOT_FOUND))?;
        let next = match (current.starting_abort, abort) {
            (Some(ProcessStartingAbort::Unauthorized), _)
            | (_, ProcessStartingAbort::Unauthorized) => ProcessStartingAbort::Unauthorized,
            _ => ProcessStartingAbort::Expired,
        };
        if current.state != ProcessState::Starting || current.starting_abort == Some(next) {
            let revision = crate::service_exposures::current_revision(&transaction)?;
            transaction.commit()?;
            return Ok(Committed::new(revision, current));
        }
        transaction.execute(
            "UPDATE processes SET starting_abort = ?2 WHERE process_id = ?1",
            params![id.as_bytes().as_slice(), starting_abort_code(next)],
        )?;
        let revision = increment_revision(&transaction)?;
        let record = load(&transaction, id)?.ok_or(StoreError::SchemaMismatch {
            detail: "an updated Process could not be read back",
        })?;
        transaction.commit()?;
        Ok(Committed::new(revision, record))
    }

    /// Clears a persisted `Expired` abort intent on a `starting` Process when re-adopting an
    /// already-active authorized child; never clears `Unauthorized`.
    ///
    /// # Errors
    /// Returns `Protocol(NOT_FOUND)` for an unknown Process or [`StoreError`] on storage failure.
    pub fn clear_process_starting_expired_abort(
        &mut self,
        id: ProcessId,
    ) -> Result<Committed<ProcessRecord>, StoreError> {
        let transaction = self.immediate()?;
        let current =
            load(&transaction, id)?.ok_or(StoreError::Protocol(ProtocolError::NOT_FOUND))?;
        if current.state != ProcessState::Starting
            || current.starting_abort != Some(ProcessStartingAbort::Expired)
        {
            let revision = crate::service_exposures::current_revision(&transaction)?;
            transaction.commit()?;
            return Ok(Committed::new(revision, current));
        }
        transaction.execute(
            "UPDATE processes SET starting_abort = NULL WHERE process_id = ?1",
            [id.as_bytes().as_slice()],
        )?;
        let revision = increment_revision(&transaction)?;
        let record = load(&transaction, id)?.ok_or(StoreError::SchemaMismatch {
            detail: "an updated Process could not be read back",
        })?;
        transaction.commit()?;
        Ok(Committed::new(revision, record))
    }
}
