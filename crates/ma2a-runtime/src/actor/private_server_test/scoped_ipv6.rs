use std::net::{SocketAddr, SocketAddrV6};

use super::{
    TestResult,
    same_port_deactivation::{assert_relay_state, setup_tls_relay},
    tls_retry::native_tls_config,
};
use crate::actor::relay_server::find_bindable_link_local_pair;

#[tokio::test]
async fn scoped_link_local_replacement_with_unavailable_destination_keeps_original_reachable()
-> TestResult {
    let Some((ip, scope_id, unavailable_scope)) = find_bindable_link_local_pair() else {
        return Ok(());
    };
    let initial = SocketAddr::V6(SocketAddrV6::new(ip, 0, 0, scope_id));
    let (_state, runtime, space, transport, bound) =
        setup_tls_relay("scoped-link-local-unavailable", initial).await?;
    assert_eq!(
        bound,
        SocketAddr::V6(SocketAddrV6::new(ip, bound.port(), 0, scope_id))
    );
    drop(tokio::net::TcpStream::connect(bound).await?);

    let handle = runtime.handle();
    let replacement = SocketAddr::V6(SocketAddrV6::new(ip, bound.port(), 0, unavailable_scope));
    assert!(
        handle
            .set_relay_configuration(native_tls_config(space, replacement, transport))
            .await
            .is_err()
    );
    assert_relay_state(&handle, (bound, initial), true).await?;
    drop(tokio::net::TcpStream::connect(bound).await?);

    runtime.shutdown().await?;
    Ok(())
}
