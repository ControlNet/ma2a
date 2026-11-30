//! Durable bounded local mutation replay retention tests.

#[path = "common/support.rs"]
mod support;

use ma2a_core::RequestId;
use ma2a_store::{
    LOCAL_MUTATION_REPLAY_MAX_BYTES, LOCAL_MUTATION_REPLAY_MAX_ENTRIES,
    LOCAL_MUTATION_REPLAY_MAX_RESULT_BYTES, MutationReplayAdmission, MutationReplayRecord,
    MutationReplayRequest, Repository, StoreConfig,
};
use rusqlite::Connection;
use support::{TempState, TestResult};

fn request_id(value: u16) -> Result<RequestId, ma2a_core::ProtocolError> {
    RequestId::try_from(value.to_be_bytes().repeat(8).as_slice())
}

fn admit_fresh(
    repository: &mut Repository,
    (id, fingerprint): (RequestId, [u8; 32]),
    initial_retryable: bool,
) -> TestResult {
    assert_eq!(
        repository.admit_mutation_replay(
            MutationReplayRequest::new(id, fingerprint),
            initial_retryable
        )?,
        MutationReplayAdmission::Proceed {
            retryable_fence: false,
        }
    );
    Ok(())
}

fn record(
    value: u16,
    result: Vec<u8>,
) -> Result<MutationReplayRecord, Box<dyn std::error::Error + Send + Sync>> {
    Ok(MutationReplayRecord::new(
        MutationReplayRequest::new(request_id(value)?, [u8::try_from(value % 251)?; 32]),
        7,
        result,
    )?)
}

#[test]
fn replay_entries_survive_reopen_and_evict_oldest_by_count() -> TestResult {
    // Given
    let state = TempState::new("mutation-replay-count")?;
    let config = StoreConfig::new(state.path());
    let mut repository = Repository::open(&config)?;
    for value in 0..=u16::try_from(LOCAL_MUTATION_REPLAY_MAX_ENTRIES)? {
        let replay = record(value, vec![b'x'])?;
        admit_fresh(
            &mut repository,
            (replay.request_id(), replay.fingerprint()),
            false,
        )?;
        repository.record_mutation_replay(&replay)?;
    }
    drop(repository);

    // When
    let repository = Repository::open(&config)?;

    // Then
    assert_eq!(
        repository.mutation_replay(request_id(0)?)?,
        Some(ma2a_store::MutationReplayState::Pending([0; 32]))
    );
    let retained = repository
        .mutation_replay(request_id(1)?)?
        .ok_or("oldest retained replay missing")?;
    let ma2a_store::MutationReplayState::Completed(retained) = retained else {
        return Err("retained replay did not complete".into());
    };
    assert_eq!(retained.response(), b"x");
    assert_eq!(replay_count(&config)?, LOCAL_MUTATION_REPLAY_MAX_ENTRIES);
    Ok(())
}

#[test]
fn replay_entries_evict_oldest_until_byte_budget_is_met() -> TestResult {
    // Given
    let state = TempState::new("mutation-replay-bytes")?;
    let config = StoreConfig::new(state.path());
    let mut repository = Repository::open(&config)?;
    let entry_count = LOCAL_MUTATION_REPLAY_MAX_BYTES
        .checked_div(LOCAL_MUTATION_REPLAY_MAX_RESULT_BYTES)
        .ok_or("invalid replay byte budget")?;
    for value in 0..=u16::try_from(entry_count)? {
        let replay = record(value, vec![b'y'; LOCAL_MUTATION_REPLAY_MAX_RESULT_BYTES])?;
        admit_fresh(
            &mut repository,
            (replay.request_id(), replay.fingerprint()),
            false,
        )?;
        repository.record_mutation_replay(&replay)?;
    }
    drop(repository);

    // When
    let repository = Repository::open(&config)?;

    // Then
    assert_eq!(
        repository.mutation_replay(request_id(0)?)?,
        Some(ma2a_store::MutationReplayState::Pending([0; 32]))
    );
    assert!(repository.mutation_replay(request_id(1)?)?.is_some());
    assert!(replay_bytes(&config)? <= LOCAL_MUTATION_REPLAY_MAX_BYTES);
    Ok(())
}

#[test]
fn replay_insert_and_required_eviction_are_one_transaction() -> TestResult {
    // Given
    let state = TempState::new("mutation-replay-atomicity")?;
    let config = StoreConfig::new(state.path());
    let mut repository = Repository::open(&config)?;
    let full_entries = LOCAL_MUTATION_REPLAY_MAX_BYTES
        .checked_div(LOCAL_MUTATION_REPLAY_MAX_RESULT_BYTES)
        .ok_or("invalid replay byte budget")?;
    for value in 0..u16::try_from(full_entries)? {
        let replay = record(value, vec![b'z'; LOCAL_MUTATION_REPLAY_MAX_RESULT_BYTES])?;
        admit_fresh(
            &mut repository,
            (replay.request_id(), replay.fingerprint()),
            false,
        )?;
        repository.record_mutation_replay(&replay)?;
    }
    let rejected_id = u16::try_from(full_entries)?;
    let rejected = record(rejected_id, vec![b'z'])?;
    admit_fresh(
        &mut repository,
        (rejected.request_id(), rejected.fingerprint()),
        false,
    )?;
    drop(repository);
    let connection = Connection::open(config.database_path())?;
    connection.execute_batch(
        "CREATE TRIGGER reject_replay_eviction BEFORE DELETE ON local_mutation_replay
         BEGIN SELECT RAISE(ABORT, 'reject replay eviction'); END;",
    )?;
    drop(connection);
    let mut repository = Repository::open(&config)?;

    // When
    let result = repository.record_mutation_replay(&rejected);
    drop(repository);

    // Then
    assert!(result.is_err());
    let repository = Repository::open(&config)?;
    assert!(repository.mutation_replay(request_id(0)?)?.is_some());
    assert_eq!(
        repository.mutation_replay(request_id(rejected_id)?)?,
        Some(ma2a_store::MutationReplayState::Pending(
            rejected.fingerprint()
        ))
    );
    assert_eq!(replay_count(&config)?, full_entries + 1);
    assert_eq!(replay_bytes(&config)?, LOCAL_MUTATION_REPLAY_MAX_BYTES);
    Ok(())
}

#[test]
fn pending_replay_survives_reopen_without_a_success_result() -> TestResult {
    // Given
    let state = TempState::new("mutation-replay-pending")?;
    let config = StoreConfig::new(state.path());
    let mut repository = Repository::open(&config)?;
    let id = request_id(9)?;
    admit_fresh(&mut repository, (id, [9; 32]), false)?;
    drop(repository);

    // When
    let repository = Repository::open(&config)?;

    // Then
    assert_eq!(
        repository.mutation_replay(id)?,
        Some(ma2a_store::MutationReplayState::Pending([9; 32]))
    );
    Ok(())
}

#[test]
fn reclaiming_abandoned_reservations_frees_capacity_but_keeps_their_fences() -> TestResult {
    // Given: a full table of reservations that no process will ever settle.
    let state = TempState::new("mutation-replay-reclaim")?;
    let config = StoreConfig::new(state.path());
    let mut repository = Repository::open(&config)?;
    let limit = u16::try_from(LOCAL_MUTATION_REPLAY_MAX_ENTRIES)?;
    for value in 0..limit {
        admit_fresh(&mut repository, (request_id(value)?, [3; 32]), false)?;
    }
    assert!(
        repository
            .admit_mutation_replay(
                MutationReplayRequest::new(request_id(limit)?, [4; 32]),
                false
            )
            .is_err()
    );
    repository.record_mutation_replay(&record(3, vec![1])?)?;

    // When
    let reclaimed = repository.reclaim_abandoned_mutation_replays()?;

    // Then: capacity is back, and every abandoned request still answers as pending.
    assert_eq!(reclaimed, LOCAL_MUTATION_REPLAY_MAX_ENTRIES - 1);
    assert_eq!(replay_count(&config)?, 1);
    admit_fresh(&mut repository, (request_id(limit)?, [4; 32]), false)?;
    assert_eq!(
        repository.mutation_replay(request_id(5)?)?,
        Some(ma2a_store::MutationReplayState::Pending([3; 32]))
    );
    assert!(matches!(
        repository.mutation_replay(request_id(3)?)?,
        Some(ma2a_store::MutationReplayState::Completed(_))
    ));
    Ok(())
}

fn replay_count(config: &StoreConfig) -> Result<usize, rusqlite::Error> {
    Connection::open(config.database_path())?.query_row(
        "SELECT COUNT(*) FROM local_mutation_replay",
        [],
        |row| row.get(0),
    )
}

fn replay_bytes(config: &StoreConfig) -> Result<usize, rusqlite::Error> {
    Connection::open(config.database_path())?.query_row(
        "SELECT COALESCE(SUM(length(response)), 0) FROM local_mutation_replay",
        [],
        |row| row.get(0),
    )
}

#[test]
fn schema_five_replay_rows_gain_permanent_fences() -> TestResult {
    let state = TempState::new("replay-migration")?;
    let config = StoreConfig::new(state.path());
    let mut repository = Repository::open(&config)?;
    let completed = record(7, b"terminal".to_vec())?;
    admit_fresh(
        &mut repository,
        (completed.request_id(), completed.fingerprint()),
        false,
    )?;
    repository.record_mutation_replay(&completed)?;
    admit_fresh(&mut repository, (request_id(8)?, [8; 32]), false)?;
    drop(repository);
    // Reconstruct the real schema-5 replay layout, retaining both row states.
    let connection = Connection::open(config.database_path())?;
    connection.execute_batch("DELETE FROM schema_migrations WHERE version IN (12, 13, 14, 15, 16); DROP TABLE departure_receipts; DELETE FROM schema_migrations WHERE version = 11; DROP TABLE hosted_services; DELETE FROM schema_migrations WHERE version = 10; DROP TABLE agent_outbox; DROP TABLE agent_tool_calls; DROP TABLE agent_artifacts; DROP TABLE agent_task_events; DROP TABLE agent_tasks; DROP TABLE agent_instances; DROP TABLE agents; DELETE FROM schema_migrations WHERE version = 9; DROP TABLE processes; DELETE FROM schema_migrations WHERE version = 8; DROP TABLE service_exposures; DROP TABLE file_roots; DROP TABLE transfer_staging; DELETE FROM schema_migrations WHERE version = 7; DROP TRIGGER reserve_mutation_fence; DROP TABLE local_mutation_fences; DELETE FROM schema_migrations WHERE version = 6; PRAGMA user_version = 5;")?;
    drop(connection);
    let mut reopened = Repository::open(&config)?;
    assert!(matches!(
        reopened.mutation_replay(request_id(7)?)?,
        Some(ma2a_store::MutationReplayState::Completed(_))
    ));
    assert!(matches!(
        reopened.mutation_replay(request_id(8)?)?,
        Some(ma2a_store::MutationReplayState::Pending(_))
    ));
    // Simulate response eviction: the migrated identity still fences admission.
    Connection::open(config.database_path())?.execute(
        "DELETE FROM local_mutation_replay WHERE request_id = ?1",
        [completed.request_id().as_bytes().as_slice()],
    )?;
    assert_eq!(
        reopened.mutation_replay(completed.request_id())?,
        Some(ma2a_store::MutationReplayState::Pending(
            completed.fingerprint()
        ))
    );
    assert_eq!(
        reopened.admit_mutation_replay(
            MutationReplayRequest::new(completed.request_id(), completed.fingerprint()),
            false,
        )?,
        MutationReplayAdmission::Pending
    );
    Ok(())
}

#[test]
fn retryable_fence_rejects_changed_fingerprint_and_completes_on_exact_retry() -> TestResult {
    let state = TempState::new("replay-retryable")?;
    let config = StoreConfig::new(state.path());
    let mut repository = Repository::open(&config)?;
    let id = request_id(42)?;
    let fp = [0x42; 32];
    let other_fp = [0x99; 32];

    admit_fresh(&mut repository, (id, fp), false)?;
    repository.defer_mutation_replay(id)?;
    drop(repository);

    let mut reopened = Repository::open(&config)?;
    assert_eq!(
        reopened.mutation_replay(id)?,
        Some(ma2a_store::MutationReplayState::Retryable(fp))
    );
    assert_eq!(
        reopened.admit_mutation_replay(MutationReplayRequest::new(id, other_fp), false)?,
        MutationReplayAdmission::Conflict
    );

    // Exact retry re-reserves to Pending, and a transient abort keeps the retryable fence.
    assert_eq!(
        reopened.admit_mutation_replay(MutationReplayRequest::new(id, fp), false)?,
        MutationReplayAdmission::Proceed {
            retryable_fence: true,
        }
    );
    assert_eq!(
        reopened.mutation_replay(id)?,
        Some(ma2a_store::MutationReplayState::Pending(fp))
    );
    reopened.abort_mutation_replay(id)?;
    assert_eq!(
        reopened.mutation_replay(id)?,
        Some(ma2a_store::MutationReplayState::Retryable(fp))
    );

    // Reclaiming an abandoned in-flight retry preserves Retryable.
    assert_eq!(
        reopened.admit_mutation_replay(MutationReplayRequest::new(id, fp), false)?,
        MutationReplayAdmission::Proceed {
            retryable_fence: true,
        }
    );
    assert_eq!(reopened.reclaim_abandoned_mutation_replays()?, 1);
    assert_eq!(
        reopened.mutation_replay(id)?,
        Some(ma2a_store::MutationReplayState::Retryable(fp))
    );

    // Completing clears retryable so later eviction stays non-retryable Pending.
    assert_eq!(
        reopened.admit_mutation_replay(MutationReplayRequest::new(id, fp), false)?,
        MutationReplayAdmission::Proceed {
            retryable_fence: true,
        }
    );
    let done = MutationReplayRecord::new(MutationReplayRequest::new(id, fp), 9, b"ok".to_vec())?;
    reopened.record_mutation_replay(&done)?;
    assert_eq!(
        reopened.admit_mutation_replay(MutationReplayRequest::new(id, fp), false)?,
        MutationReplayAdmission::Completed(done.clone())
    );
    assert_eq!(
        reopened.mutation_replay(id)?,
        Some(ma2a_store::MutationReplayState::Completed(done))
    );
    Connection::open(config.database_path())?.execute(
        "DELETE FROM local_mutation_replay WHERE request_id = ?1",
        [id.as_bytes().as_slice()],
    )?;
    assert_eq!(
        reopened.mutation_replay(id)?,
        Some(ma2a_store::MutationReplayState::Pending(fp))
    );
    assert_eq!(
        reopened.admit_mutation_replay(MutationReplayRequest::new(id, fp), false)?,
        MutationReplayAdmission::Pending
    );
    Ok(())
}

#[test]
fn initial_retryable_reservation_survives_reclaim_but_releases_on_initial_no_effect() -> TestResult
{
    let state = TempState::new("replay-initial-retryable")?;
    let config = StoreConfig::new(state.path());
    let mut repository = Repository::open(&config)?;
    let crashed_id = request_id(51)?;
    let released_id = request_id(52)?;
    let fp = [0x51; 32];
    let other_fp = [0x52; 32];

    // An initial retryable reservation looks Pending while in flight, and becomes Retryable on reclaim.
    admit_fresh(&mut repository, (crashed_id, fp), true)?;
    assert_eq!(
        repository.mutation_replay(crashed_id)?,
        Some(ma2a_store::MutationReplayState::Pending(fp))
    );
    assert_eq!(repository.reclaim_abandoned_mutation_replays()?, 1);
    assert_eq!(
        repository.mutation_replay(crashed_id)?,
        Some(ma2a_store::MutationReplayState::Retryable(fp))
    );
    assert_eq!(
        repository.admit_mutation_replay(MutationReplayRequest::new(crashed_id, other_fp), true)?,
        MutationReplayAdmission::Conflict
    );

    // An initial retryable reservation that gets a known no-effect refusal releases completely.
    admit_fresh(&mut repository, (released_id, fp), true)?;
    repository.release_mutation_replay(released_id)?;
    assert_eq!(repository.mutation_replay(released_id)?, None);
    admit_fresh(&mut repository, (released_id, other_fp), false)?;
    Ok(())
}
