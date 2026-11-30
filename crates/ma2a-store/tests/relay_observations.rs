//! Relay and Endpoint observation replays that change nothing.

#[path = "common/support.rs"]
mod support;

use ma2a_store::{EndpointObservationUpdate, RelayObservation, Repository, StoreConfig};
use rusqlite::Connection;
use support::{TempState, TestResult};

fn observation(relay_url: String, latency_ms: u64) -> RelayObservation {
    RelayObservation {
        relay_url,
        observed_at_ms: 70,
        expires_at_ms: 90,
        reachable: true,
        latency_ms: Some(latency_ms),
        observed_state: b"observed".to_vec(),
    }
}

#[test]
fn replaying_the_same_observations_in_any_order_keeps_the_revision() -> TestResult {
    // Given two observations in descending URL order.
    let state = TempState::new("relay-observation-replay")?;
    let config = StoreConfig::new(state.path());
    let mut repository = Repository::open(&config)?;
    let first = observation("https://relay-b.invalid/".to_owned(), 4);
    let second = observation("https://relay-a.invalid/".to_owned(), 5);
    let revision = repository.replace_relay_observations(&[first.clone(), second.clone()])?;

    // When the same batch is replayed, in the same and in the other order.
    let same = repository.replace_relay_observations(&[first.clone(), second.clone()])?;
    let swapped = repository.replace_relay_observations(&[second.clone(), first.clone()])?;
    let changed =
        repository.replace_relay_observations(&[first, observation(second.relay_url, 6)])?;

    // Then only the changed batch advances the revision, and only once.
    assert_eq!(same, revision);
    assert_eq!(swapped, revision);
    assert_eq!(changed, revision + 1);
    Ok(())
}

#[test]
fn concurrent_identical_replacements_advance_the_revision_once() -> TestResult {
    // Given two connections to one Store, and a third holding the write lock.
    let state = TempState::new("relay-observation-concurrent")?;
    let config = StoreConfig::new(state.path());
    let repositories = [Repository::open(&config)?, Repository::open(&config)?];
    let before = repositories[0].revision()?;
    let holder = Connection::open(config.database_path())?;
    holder.execute_batch("BEGIN IMMEDIATE")?;

    // When both replace the empty set with the same row while the lock is held.
    let writers = repositories.map(|mut repository| {
        std::thread::spawn(move || {
            repository
                .replace_relay_observations(&[observation("https://relay.invalid/".to_owned(), 4)])
        })
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    holder.execute_batch("COMMIT")?;
    let mut revisions = Vec::new();
    for writer in writers {
        revisions.push(writer.join().map_err(|_| "writer panicked")??);
    }

    // Then the change is committed once, and both callers see that one revision.
    assert_eq!(revisions, vec![before + 1, before + 1]);
    Ok(())
}

#[test]
fn concurrent_identical_endpoint_observations_advance_the_revision_once() -> TestResult {
    // Given two connections to one Store, and a third holding the write lock.
    let state = TempState::new("endpoint-observation-concurrent")?;
    let config = StoreConfig::new(state.path());
    let repositories = [Repository::open(&config)?, Repository::open(&config)?];
    let before = repositories[0].revision()?;
    let holder = Connection::open(config.database_path())?;
    holder.execute_batch("BEGIN IMMEDIATE")?;

    // When both record the same changed observation while the lock is held.
    let writers = repositories.map(|mut repository| {
        std::thread::spawn(move || {
            repository.record_endpoint_observation_if_changed(&EndpointObservationUpdate {
                observed_at_ms: 70,
                ready: true,
                direct_address_count: 2,
                relay_address_count: 1,
                membership_count: 3,
            })
        })
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    holder.execute_batch("COMMIT")?;
    let mut revisions = Vec::new();
    for writer in writers {
        revisions.push(writer.join().map_err(|_| "writer panicked")??);
    }

    // Then the change is committed once, and both callers see that one revision.
    assert_eq!(revisions, vec![before + 1, before + 1]);
    Ok(())
}
