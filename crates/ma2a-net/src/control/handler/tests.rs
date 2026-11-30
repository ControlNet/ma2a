use std::io;

use iroh::{
    Endpoint, RelayMode, address_lookup::memory::MemoryLookup, endpoint::presets, protocol::Router,
};
use tokio::sync::mpsc;

use super::{ControlHandler, ControlMetrics};
use crate::{CONTROL_ALPN, CONTROL_GLOBAL_LIMIT, CONTROL_PER_PEER_LIMIT, EndpointSecret};

type TestResult<T = ()> = Result<T, io::Error>;

async fn test_endpoint(provenance: &'static str) -> TestResult<Endpoint> {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_address_lookup()
        .address_lookup(MemoryLookup::with_provenance(provenance))
        .bind()
        .await
        .map_err(io::Error::other)
}

#[tokio::test]
async fn global_limit_exhaustion_closes_stream_before_body_read() -> TestResult {
    // Given
    let server = test_endpoint("ma2a_control_global_limit_server").await?;
    let (calls, _received_calls) = mpsc::channel(1);
    let handler = ControlHandler::new(Some(calls), ControlMetrics::default());
    let permits = (0..CONTROL_GLOBAL_LIMIT)
        .map(|_| {
            handler
                .limiter
                .try_acquire(EndpointSecret::generate().endpoint_id())
                .ok_or_else(|| io::Error::other("global control permit missing"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let router = Router::builder(server)
        .accept(CONTROL_ALPN, handler)
        .spawn();
    let client = test_endpoint("ma2a_control_global_limit_client").await?;
    let connection = client
        .connect(router.endpoint().addr(), CONTROL_ALPN)
        .await
        .map_err(io::Error::other)?;
    let (mut send, mut receive) = connection.open_bi().await.map_err(io::Error::other)?;

    // When
    send.finish().map_err(io::Error::other)?;
    let mut status = [0_u8; 1];
    let result = receive.read_exact(&mut status).await;

    // Then
    assert!(result.is_err());
    drop(permits);
    connection.close(0_u8.into(), b"");
    client.close().await;
    router.shutdown().await.map_err(io::Error::other)?;
    Ok(())
}

#[tokio::test]
async fn an_answered_peer_that_keeps_its_connection_holds_no_slot() -> TestResult {
    // Given: every call is rejected, and the peer reads its answer but never closes.
    let server = test_endpoint("ma2a_control_slot_release_server").await?;
    let (calls, mut received_calls) = mpsc::channel(1);
    let handler = ControlHandler::new(Some(calls), ControlMetrics::default());
    let limiter = handler.limiter.clone();
    let rejecting = tokio::spawn(async move {
        while let Some(call) = received_calls.recv().await {
            crate::ControlCall::reject(call, crate::ControlRejection::Unauthorized);
        }
    });
    let router = Router::builder(server)
        .accept(CONTROL_ALPN, handler)
        .spawn();
    let client = test_endpoint("ma2a_control_slot_release_client").await?;
    let connection = client
        .connect(router.endpoint().addr(), CONTROL_ALPN)
        .await
        .map_err(io::Error::other)?;
    let (mut send, mut receive) = connection.open_bi().await.map_err(io::Error::other)?;
    send.finish().map_err(io::Error::other)?;
    let mut status = [0_u8; 1];
    receive
        .read_exact(&mut status)
        .await
        .map_err(io::Error::other)?;

    // When: the connection stays open well inside the handler's ten-second wait for it.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // Then: every slot is free again.
    let permits = (0..CONTROL_GLOBAL_LIMIT)
        .map(|_| limiter.try_acquire(EndpointSecret::generate().endpoint_id()))
        .collect::<Option<Vec<_>>>();
    assert!(permits.is_some());
    drop(permits);
    connection.close(0_u8.into(), b"");
    client.close().await;
    router.shutdown().await.map_err(io::Error::other)?;
    rejecting.abort();
    Ok(())
}

#[test]
fn peer_limit_rejects_excess_and_drop_releases_capacity() {
    // Given
    let handler = ControlHandler::new(None, ControlMetrics::default());
    let peer = EndpointSecret::generate().endpoint_id();
    let mut permits = (0..CONTROL_PER_PEER_LIMIT)
        .map(|_| {
            handler
                .limiter
                .try_acquire(peer)
                .expect("within per-peer limit")
        })
        .collect::<Vec<_>>();
    assert_eq!(permits.len(), 2);

    // When
    let excess = handler.limiter.try_acquire(peer);
    permits.pop();
    let replacement = handler.limiter.try_acquire(peer);

    // Then
    assert!(excess.is_none());
    assert!(replacement.is_some());
}

#[test]
fn global_limit_rejects_excess_and_drop_releases_capacity() {
    // Given
    let handler = ControlHandler::new(None, ControlMetrics::default());
    let mut permits = (0..CONTROL_GLOBAL_LIMIT)
        .map(|_| {
            handler
                .limiter
                .try_acquire(EndpointSecret::generate().endpoint_id())
                .expect("within global limit")
        })
        .collect::<Vec<_>>();
    assert_eq!(permits.len(), 16);
    let excess_peer = EndpointSecret::generate().endpoint_id();

    // When
    let excess = handler.limiter.try_acquire(excess_peer);
    permits.pop();
    let replacement = handler.limiter.try_acquire(excess_peer);

    // Then
    assert!(excess.is_none());
    assert!(replacement.is_some());
}
