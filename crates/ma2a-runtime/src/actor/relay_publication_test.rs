use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

use ma2a_core::{SignedPrivateRelayAdvertisementV1, SpaceId};
use ma2a_net::{PrivateRelayProviderConfig, PrivateRelayProviderLocation, PrivateRelayTransport};
use ma2a_store::{Repository, StoreConfig};

use super::relay_lifecycle_test::{NOW_MS, TempState, enabled_configuration};
use crate::{Runtime, RuntimeClock, error::RuntimeError};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug)]
struct MutableClock(AtomicI64);

impl RuntimeClock for MutableClock {
    fn now_ms(&self) -> Result<i64, RuntimeError> {
        Ok(self.0.load(Ordering::Relaxed))
    }
}

async fn maintenance_tick(handle: &super::RuntimeHandle) -> TestResult {
    let before = handle
        .control_schedules()
        .iter()
        .filter(|trigger| matches!(trigger, crate::control_sync::ControlRoundTrigger::Periodic))
        .count();
    let period = crate::control_actor::control_period(handle.status().await?.endpoint_id());
    tokio::time::advance(period).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while handle
        .control_schedules()
        .iter()
        .filter(|trigger| matches!(trigger, crate::control_sync::ControlRoundTrigger::Periodic))
        .count()
        <= before
    {
        assert!(
            std::time::Instant::now() < deadline,
            "maintenance tick did not finish"
        );
        tokio::task::yield_now().await;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn normal_publication_commits_every_space_and_resists_idle_churn() -> TestResult {
    let state = TempState::new("relay-pub-normal")?;
    let config = StoreConfig::new(&state.0);
    let clock = Arc::new(MutableClock(AtomicI64::new(NOW_MS)));
    let runtime =
        Runtime::start_with_clock(config.clone(), Arc::clone(&clock) as Arc<dyn RuntimeClock>)
            .await?;
    let handle = runtime.handle();
    let space_a = handle.create_owned_space("pub-a".to_owned()).await?;
    let space_b = handle.create_owned_space("pub-b".to_owned()).await?;
    let endpoint_id = handle.status().await?.endpoint_id();

    handle
        .set_relay_configuration(enabled_configuration(vec![space_a, space_b]))
        .await?;

    let repository = Repository::open(&config)?;
    let ad_a = repository
        .relay_advertisement(space_a, endpoint_id)?
        .ok_or("first Space advertisement missing")?;
    let ad_b = repository
        .relay_advertisement(space_b, endpoint_id)?
        .ok_or("second Space advertisement missing")?;
    assert!(ad_a.is_active() && ad_b.is_active());
    assert_eq!(ad_a.sequence(), ad_b.sequence());
    assert_eq!(ad_a.issued_at_ms(), NOW_MS);
    assert_eq!(ad_b.issued_at_ms(), NOW_MS);
    let revision = repository.revision()?;
    drop(repository);

    for _ in 0..3 {
        maintenance_tick(&handle).await?;
    }
    assert_eq!(Repository::open(&config)?.revision()?, revision);
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn store_failure_commits_nothing_and_next_tick_resigns_every_space() -> TestResult {
    let state = TempState::new("relay-pub-rollback")?;
    let config = StoreConfig::new(&state.0);
    let clock = Arc::new(MutableClock(AtomicI64::new(NOW_MS)));
    let runtime =
        Runtime::start_with_clock(config.clone(), Arc::clone(&clock) as Arc<dyn RuntimeClock>)
            .await?;
    let handle = runtime.handle();
    let endpoint_id = handle.status().await?.endpoint_id();
    let removed = handle.create_owned_space("removed".to_owned()).await?;
    let space_a = handle.create_owned_space("next-a".to_owned()).await?;
    let space_b = handle.create_owned_space("next-b".to_owned()).await?;

    handle
        .set_relay_configuration(enabled_configuration(vec![removed]))
        .await?;
    let initial = Repository::open(&config)?
        .relay_advertisement(removed, endpoint_id)?
        .ok_or("initial advertisement missing")?;

    // Fail inside the single SQLite publication transaction.
    let sql = rusqlite::Connection::open(config.database_path())?;
    sql.execute_batch(
        "CREATE TRIGGER test_relay_pub_fail BEFORE INSERT ON relay_advertisement_state
         BEGIN SELECT RAISE(ABORT, 'simulated store failure'); END;",
    )?;
    assert!(
        handle
            .set_relay_configuration(enabled_configuration(vec![space_a, space_b]))
            .await
            .is_err()
    );

    // Nothing in relay_advertisement_state changed on failure: neither new Spaces nor deactivation.
    let repository = Repository::open(&config)?;
    assert!(
        repository
            .relay_advertisement(space_a, endpoint_id)?
            .is_none()
    );
    assert!(
        repository
            .relay_advertisement(space_b, endpoint_id)?
            .is_none()
    );
    let still_active = repository
        .relay_advertisement(removed, endpoint_id)?
        .ok_or("removed Space row disappeared")?;
    assert!(still_active.is_active());
    drop(repository);

    // Clear the Store fault, advance the clock, and run the next maintenance tick.
    sql.execute_batch("DROP TRIGGER test_relay_pub_fail;")?;
    drop(sql);
    clock.0.store(NOW_MS + 10_000, Ordering::Relaxed);
    maintenance_tick(&handle).await?;

    let repository = Repository::open(&config)?;
    let ad_a = repository
        .relay_advertisement(space_a, endpoint_id)?
        .ok_or("space_a did not publish on next tick")?;
    let ad_b = repository
        .relay_advertisement(space_b, endpoint_id)?
        .ok_or("space_b did not publish on next tick")?;
    let deactivated = repository
        .relay_advertisement(removed, endpoint_id)?
        .ok_or("removed Space missing")?;
    assert!(ad_a.is_active() && ad_b.is_active());
    assert!(!deactivated.is_active());
    assert_eq!(ad_a.sequence(), ad_b.sequence());
    assert!(ad_a.sequence() > initial.sequence() + 1);
    assert_eq!(ad_a.issued_at_ms(), NOW_MS + 10_000);
    assert_eq!(ad_b.issued_at_ms(), NOW_MS + 10_000);

    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn url_change_while_clock_is_behind_deactivates_stale_url_until_catchup() -> TestResult {
    let state = TempState::new("relay-pub-url-rollback")?;
    let config = StoreConfig::new(&state.0);
    let clock = Arc::new(MutableClock(AtomicI64::new(NOW_MS)));
    let runtime =
        Runtime::start_with_clock(config.clone(), Arc::clone(&clock) as Arc<dyn RuntimeClock>)
            .await?;
    let handle = runtime.handle();
    let endpoint_id = handle.status().await?.endpoint_id();
    let space_id = handle.create_owned_space("url-space".to_owned()).await?;

    let mut cfg_a = enabled_configuration(vec![space_id]);
    cfg_a.private_relay_url = Some("https://relay-a.example.invalid/".to_owned());
    handle.set_relay_configuration(cfg_a).await?;

    clock.0.store(NOW_MS - 1_000, Ordering::Relaxed);
    let mut cfg_b = enabled_configuration(vec![space_id]);
    cfg_b.private_relay_url = Some("https://relay-b.example.invalid/".to_owned());
    handle.set_relay_configuration(cfg_b).await?;

    let prior_row = Repository::open(&config)?
        .relay_advertisement(space_id, endpoint_id)?
        .ok_or("advertisement missing")?;
    assert!(
        !prior_row.is_active(),
        "stale URL row must be deactivated while clock is behind"
    );

    clock.0.store(NOW_MS, Ordering::Relaxed);
    maintenance_tick(&handle).await?;
    let refreshed = Repository::open(&config)?
        .relay_advertisement(space_id, endpoint_id)?
        .ok_or("refreshed advertisement missing")?;
    let url =
        SignedPrivateRelayAdvertisementV1::parse_canonical_bytes(refreshed.signed_advertisement())?
            .advertisement()
            .relay_url()
            .to_string();
    assert!(refreshed.is_active());
    assert_eq!(url, "https://relay-b.example.invalid/");

    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn explicit_publication_honors_shorter_expiry_and_refuses_invalid_windows() -> TestResult {
    let state = TempState::new("explicit-expiry")?;
    let config = StoreConfig::new(&state.0);
    let clock = Arc::new(MutableClock(AtomicI64::new(NOW_MS)));
    let runtime =
        Runtime::start_with_clock(config.clone(), Arc::clone(&clock) as Arc<dyn RuntimeClock>)
            .await?;
    let handle = runtime.handle();
    let space_id = handle.create_owned_space("explicit".to_owned()).await?;
    let endpoint_id = handle.status().await?.endpoint_id();
    let relay_config = enabled_configuration(vec![space_id]);
    let provider = ma2a_net::RuntimeRelayConfiguration::try_from(relay_config)?
        .private_provider()
        .ok_or("private provider missing")?
        .clone();

    let now_ms = u64::try_from(NOW_MS)?;
    handle
        .publish_relay_advertisements(provider.clone(), now_ms + 600_000)
        .await?;
    let initial = Repository::open(&config)?
        .relay_advertisement(space_id, endpoint_id)?
        .ok_or("initial advertisement missing")?;
    assert_eq!(initial.expires_at_ms(), NOW_MS + 600_000);

    // Request a shorter expiry at the exact same URL while the ten-minute record is still current.
    handle
        .publish_relay_advertisements(provider.clone(), now_ms + 100)
        .await?;
    let shortened = Repository::open(&config)?
        .relay_advertisement(space_id, endpoint_id)?
        .ok_or("shortened advertisement missing")?;
    let decoded =
        SignedPrivateRelayAdvertisementV1::parse_canonical_bytes(shortened.signed_advertisement())?;
    assert!(shortened.sequence() > initial.sequence());
    assert_eq!(shortened.expires_at_ms(), NOW_MS + 100);
    assert_eq!(decoded.advertisement().expires_at_ms(), now_ms + 100);

    // Invalid expiry windows must be refused even when all Spaces were previously published.
    assert!(
        handle
            .publish_relay_advertisements(provider.clone(), now_ms)
            .await
            .is_err()
    );
    assert!(
        handle
            .publish_relay_advertisements(provider.clone(), now_ms - 1)
            .await
            .is_err()
    );
    assert!(
        handle
            .publish_relay_advertisements(provider, now_ms + 600_001)
            .await
            .is_err()
    );

    // Invalid expiry must also be refused when no effective Space matches.
    let unjoined_provider = PrivateRelayProviderConfig::new(
        PrivateRelayProviderLocation::new(
            "127.0.0.1:0".parse()?,
            "https://relay.example.invalid/".parse()?,
        ),
        vec![SpaceId::try_from([0xdd; 32].as_slice())?],
        PrivateRelayTransport::ExternalTlsTermination,
    )?;
    assert!(
        handle
            .publish_relay_advertisements(unjoined_provider, now_ms)
            .await
            .is_err()
    );

    runtime.shutdown().await?;
    Ok(())
}
