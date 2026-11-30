//! Tests for keeping only the usable parts of a stored relay configuration.

use ma2a_store::{RelayConfiguration, RelayTransportConfiguration};

use super::usable_relay_configuration;

fn public(url: &str) -> RelayConfiguration {
    RelayConfiguration {
        public_fallback_enabled: true,
        public_relay_urls: vec![url.to_owned()],
        private_provider_enabled: false,
        listener_address: None,
        private_relay_url: None,
        served_spaces: Vec::new(),
        transport: None,
    }
}

fn with_private(configuration: RelayConfiguration, url: &str) -> RelayConfiguration {
    RelayConfiguration {
        private_provider_enabled: true,
        listener_address: Some("127.0.0.1:3340".to_owned()),
        private_relay_url: Some(url.to_owned()),
        served_spaces: vec![ma2a_core::SpaceId::derive(b"relay-recovery")],
        transport: Some(RelayTransportConfiguration::ExternalTlsTermination),
        ..configuration
    }
}

#[test]
fn each_part_is_kept_only_while_the_runtime_can_use_it() {
    let (good, credentials) = (
        "https://relay.example.invalid",
        "https://user:secret@relay.example.invalid/",
    );
    let both = with_private(public(good), good);
    assert_eq!(usable_relay_configuration(&both), both);

    let bad_private = with_private(public(good), credentials);
    assert_eq!(usable_relay_configuration(&bad_private), public(good));

    let bad_public = with_private(public(credentials), good);
    let kept = usable_relay_configuration(&bad_public);
    assert!(!kept.public_fallback_enabled && kept.public_relay_urls.is_empty());
    assert_eq!(kept.private_relay_url.as_deref(), Some(good));

    let overlong = format!("https://relay.example.invalid/{}relay", "a/../".repeat(110));
    let kept_overlong = usable_relay_configuration(&with_private(public(&overlong), good));
    assert!(!kept_overlong.public_fallback_enabled && kept_overlong.public_relay_urls.is_empty());
    assert_eq!(kept_overlong.private_relay_url.as_deref(), Some(good));

    let neither = with_private(public(credentials), credentials);
    assert_eq!(
        usable_relay_configuration(&neither),
        RelayConfiguration {
            public_fallback_enabled: false,
            public_relay_urls: Vec::new(),
            ..public(good)
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_starts_with_unusable_private_relay_keeps_usable_public_and_leaves_store_intact()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use ma2a_store::{Repository, StoreConfig};

    let dir = std::env::temp_dir().join(format!("ma2a-relay-unusable-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&dir);
    let config = StoreConfig::new(&dir);
    let good_public = "https://relay.example.invalid";
    let bad_private = "https://user:secret@relay.example.invalid/";
    Repository::open(&config)?
        .set_relay_configuration(&with_private(public(good_public), bad_private))?;

    let runtime = crate::Runtime::start(config.clone()).await?;
    let relay_status = runtime.handle().relay_status().await?;
    let snapshot = runtime.handle().snapshot().await?.to_value();
    runtime.shutdown().await?;

    assert!(relay_status.configuration.public_fallback_enabled);
    assert_eq!(
        relay_status.configuration.public_relay_urls,
        vec![good_public.to_owned()]
    );
    assert!(!relay_status.configuration.private_provider_enabled);
    assert!(relay_status.applied_private.is_none());
    assert_eq!(
        snapshot.pointer("/public_relay_fallbacks/0/relay_url"),
        Some(&serde_json::json!("https://relay.example.invalid/"))
    );
    assert_eq!(
        snapshot.pointer("/observed_relay_state/private_relay_provider_running"),
        Some(&serde_json::json!(false))
    );

    let stored = Repository::open(&config)?.relay_configuration()?;
    assert!(stored.private_provider_enabled);
    assert_eq!(stored.private_relay_url.as_deref(), Some(bad_private));
    let _cleanup = std::fs::remove_dir_all(&dir);
    Ok(())
}
