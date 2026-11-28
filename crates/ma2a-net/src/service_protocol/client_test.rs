use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use iroh::{
    Endpoint, RelayMode,
    address_lookup::memory::MemoryLookup,
    endpoint::{Connection, QuicTransportConfig, VarInt, presets},
    protocol::{AcceptError, ProtocolHandler, Router},
};
use ma2a_core::{EndpointId, ServiceKind};

use super::ServiceClient;
use crate::{ConnectionManager, SHELL_ALPN};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Accepts connections, counts them, and holds them open without granting extra streams.
#[derive(Clone, Debug)]
struct SingleStreamPeer {
    accepted: Arc<AtomicUsize>,
}

impl ProtocolHandler for SingleStreamPeer {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.accepted.fetch_add(1, Ordering::Relaxed);
        connection.closed().await;
        Ok(())
    }
}

#[tokio::test]
async fn timed_out_open_evicts_stalled_cached_connection_for_fresh_dial() -> TestResult {
    let accepted = Arc::new(AtomicUsize::new(0));
    let transport = QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(VarInt::from_u32(1))
        .build();
    let server = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_address_lookup()
        .transport_config(transport)
        .bind()
        .await
        .map_err(io::Error::other)?;
    let target = EndpointId::from(server.id());
    let lookup = MemoryLookup::new();
    lookup.add_endpoint_info(server.addr());
    let router = Router::builder(server)
        .accept(
            SHELL_ALPN,
            SingleStreamPeer {
                accepted: Arc::clone(&accepted),
            },
        )
        .spawn();

    let endpoint = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_address_lookup()
        .address_lookup(lookup)
        .bind()
        .await
        .map_err(io::Error::other)?;
    let manager = ConnectionManager::new(endpoint.clone());
    let client = ServiceClient::new(manager.clone());

    // First open consumes the single bidirectional stream credit and caches the connection.
    let first_stream = client.open(target, ServiceKind::Shell).await?;
    assert_eq!(accepted.load(Ordering::Relaxed), 1);

    // Second open uses the cached connection, blocks in `open_bi()`, and is cancelled by timeout.
    let stalled = tokio::time::timeout(
        Duration::from_millis(100),
        client.open(target, ServiceKind::Shell),
    )
    .await;
    assert!(stalled.is_err(), "expected stalled open to time out");

    // Third open must dial a fresh connection because the cancelled attempt evicted the stalled
    // cached entry, even while `first_stream` remains open.
    let fresh_stream = tokio::time::timeout(
        Duration::from_secs(2),
        client.open(target, ServiceKind::Shell),
    )
    .await
    .map_err(|_| io::Error::other("fresh open timed out on stale cached connection"))??;
    assert_eq!(accepted.load(Ordering::Relaxed), 2);

    drop(fresh_stream);
    drop(first_stream);
    manager.shutdown().await;
    endpoint.close().await;
    router.shutdown().await.map_err(io::Error::other)?;
    Ok(())
}
