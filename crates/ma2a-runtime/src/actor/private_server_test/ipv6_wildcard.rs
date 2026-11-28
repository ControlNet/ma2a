#[cfg(any(target_os = "linux", windows))]
use super::{
    TestResult,
    same_port_deactivation::{assert_relay_state, setup_tls_relay},
    tls_retry::native_tls_config,
};

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn ipv6_wildcard_to_occupied_ipv4_loopback_keeps_old_relay_online() -> TestResult {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    use super::tick;

    let ipv6_wildcard: SocketAddr = (Ipv6Addr::UNSPECIFIED, 0).into();
    let (_state, runtime, space, transport, bound) =
        setup_tls_relay("ipv6-wildcard-v4-occupied", ipv6_wildcard).await?;
    let handle = runtime.handle();
    let ipv6_loopback: SocketAddr = (Ipv6Addr::LOCALHOST, bound.port()).into();
    drop(tokio::net::TcpStream::connect(ipv6_loopback).await?);

    let ipv4_loopback: SocketAddr = (Ipv4Addr::LOCALHOST, bound.port()).into();
    let occupied_v4 = std::net::TcpListener::bind(ipv4_loopback)?;
    assert!(
        handle
            .set_relay_configuration(native_tls_config(space, ipv4_loopback, transport.clone()))
            .await
            .is_err()
    );
    assert_relay_state(&handle, (bound, ipv6_wildcard), true).await?;
    drop(tokio::net::TcpStream::connect(ipv6_loopback).await?);

    drop(occupied_v4);
    tick(&handle).await;
    assert_relay_state(&handle, (ipv4_loopback, ipv4_loopback), false).await?;

    let occupied_v6 = std::net::TcpListener::bind(bound)?;
    assert!(
        handle
            .set_relay_configuration(native_tls_config(space, bound, transport))
            .await
            .is_err()
    );
    assert_relay_state(&handle, (ipv4_loopback, ipv4_loopback), true).await?;
    drop(tokio::net::TcpStream::connect(ipv4_loopback).await?);

    drop(occupied_v6);
    tick(&handle).await;
    assert_relay_state(&handle, (bound, bound), false).await?;
    runtime.shutdown().await?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn ipv6_wildcard_and_ipv4_loopback_same_port_reconfiguration_succeeds() -> TestResult {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    let ipv6_wildcard: SocketAddr = (Ipv6Addr::UNSPECIFIED, 0).into();
    let (_state, runtime, space, transport, bound) =
        setup_tls_relay("ipv6-wildcard-v4-dualstack", ipv6_wildcard).await?;
    let handle = runtime.handle();
    let ipv4_loopback: SocketAddr = (Ipv4Addr::LOCALHOST, bound.port()).into();
    if std::fs::read_to_string("/proc/sys/net/ipv6/bindv6only")
        .is_ok_and(|value| value.trim() == "0")
    {
        assert_eq!(
            std::net::TcpListener::bind(ipv4_loopback)
                .expect_err("dual-stack [::] must occupy same-port IPv4")
                .kind(),
            std::io::ErrorKind::AddrInUse
        );
    }

    handle
        .set_relay_configuration(native_tls_config(space, ipv4_loopback, transport.clone()))
        .await?;
    assert_relay_state(&handle, (ipv4_loopback, ipv4_loopback), false).await?;

    handle
        .set_relay_configuration(native_tls_config(space, bound, transport))
        .await?;
    assert_relay_state(&handle, (bound, bound), false).await?;
    runtime.shutdown().await?;
    Ok(())
}

#[cfg(any(target_os = "linux", windows))]
struct ProspectiveOnlyV6Guard;

#[cfg(any(target_os = "linux", windows))]
impl Drop for ProspectiveOnlyV6Guard {
    fn drop(&mut self) {
        *crate::actor::relay_server::PROPOSED_IPV6_ONLY_OVERRIDE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn dual_stack_wildcard_relay_stops_before_ipv4_replacement_when_prospective_is_ipv6_only()
-> TestResult {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    let _serial = crate::actor::relay_server::PROPOSED_IPV6_ONLY_TEST_LOCK
        .lock()
        .await;
    let ipv6_wildcard: SocketAddr = (Ipv6Addr::UNSPECIFIED, 0).into();
    let (_state, runtime, space, transport, bound) =
        setup_tls_relay("dual-stack-relay-prospective-v6only", ipv6_wildcard).await?;
    let handle = runtime.handle();
    if std::fs::read_to_string("/proc/sys/net/ipv6/bindv6only")
        .is_ok_and(|value| value.trim() == "0")
    {
        *crate::actor::relay_server::PROPOSED_IPV6_ONLY_OVERRIDE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(true);
        let _guard = ProspectiveOnlyV6Guard;
        let ipv4_loopback: SocketAddr = (Ipv4Addr::LOCALHOST, bound.port()).into();
        handle
            .set_relay_configuration(native_tls_config(space, ipv4_loopback, transport))
            .await?;
        assert_relay_state(&handle, (ipv4_loopback, ipv4_loopback), false).await?;
    }
    runtime.shutdown().await?;
    Ok(())
}

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn ipv6_only_wildcard_relay_survives_occupied_ipv4_when_prospective_is_dual_stack()
-> TestResult {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    let _serial = crate::actor::relay_server::PROPOSED_IPV6_ONLY_TEST_LOCK
        .lock()
        .await;
    let ipv6_wildcard: SocketAddr = (Ipv6Addr::UNSPECIFIED, 0).into();
    let (_state, runtime, space, transport, bound) =
        setup_tls_relay("v6only-relay-prospective-dualstack", ipv6_wildcard).await?;
    let handle = runtime.handle();
    let ipv4_loopback: SocketAddr = (Ipv4Addr::LOCALHOST, bound.port()).into();
    let occupied_v4 = std::net::TcpListener::bind(ipv4_loopback)?;

    *crate::actor::relay_server::PROPOSED_IPV6_ONLY_OVERRIDE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(false);
    let _guard = ProspectiveOnlyV6Guard;
    assert!(
        handle
            .set_relay_configuration(native_tls_config(space, ipv4_loopback, transport))
            .await
            .is_err()
    );
    assert_relay_state(&handle, (bound, ipv6_wildcard), true).await?;
    drop(tokio::net::TcpStream::connect((Ipv6Addr::LOCALHOST, bound.port())).await?);
    drop(occupied_v4);
    runtime.shutdown().await?;
    Ok(())
}

#[cfg(any(target_os = "linux", windows))]
#[tokio::test]
async fn ipv4_loopback_transitions_to_mapped_ipv4_and_mapped_wildcard_on_same_port() -> TestResult {
    use std::net::{Ipv4Addr, SocketAddr};

    let ipv4_loopback: SocketAddr = (Ipv4Addr::LOCALHOST, 0).into();
    let (_state, runtime, space, transport, bound) =
        setup_tls_relay("v4-to-mapped-same-port", ipv4_loopback).await?;
    let handle = runtime.handle();

    let mapped_loopback: SocketAddr = format!("[::ffff:127.0.0.1]:{}", bound.port()).parse()?;
    handle
        .set_relay_configuration(native_tls_config(space, mapped_loopback, transport.clone()))
        .await?;
    assert_relay_state(&handle, (bound, mapped_loopback), false).await?;

    let mapped_wildcard: SocketAddr = format!("[::ffff:0.0.0.0]:{}", bound.port()).parse()?;
    let wildcard_v4: SocketAddr = (Ipv4Addr::UNSPECIFIED, bound.port()).into();
    handle
        .set_relay_configuration(native_tls_config(space, mapped_wildcard, transport))
        .await?;
    assert_relay_state(&handle, (wildcard_v4, mapped_wildcard), false).await?;

    runtime.shutdown().await?;
    Ok(())
}
