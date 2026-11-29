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

#[cfg(target_os = "linux")]
#[tokio::test]
async fn dual_stack_wildcard_relay_stops_before_ipv4_replacement_when_prospective_is_ipv6_only()
-> TestResult {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    let ipv6_wildcard: SocketAddr = (Ipv6Addr::UNSPECIFIED, 0).into();
    let (_state, runtime, space, transport, bound) =
        setup_tls_relay("dual-stack-relay-prospective-v6only", ipv6_wildcard).await?;
    let handle = runtime.handle();
    if std::fs::read_to_string("/proc/sys/net/ipv6/bindv6only")
        .is_ok_and(|value| value.trim() == "0")
    {
        handle.set_proposed_ipv6_only_override(Some(true));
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
#[tokio::test]
async fn ipv6_only_wildcard_relay_survives_occupied_ipv4_when_prospective_is_dual_stack()
-> TestResult {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    let ipv6_wildcard: SocketAddr = (Ipv6Addr::UNSPECIFIED, 0).into();
    let (_state, runtime, space, transport, bound) =
        setup_tls_relay("v6only-relay-prospective-dualstack", ipv6_wildcard).await?;
    let handle = runtime.handle();
    let ipv4_loopback: SocketAddr = (Ipv4Addr::LOCALHOST, bound.port()).into();
    let occupied_v4 = std::net::TcpListener::bind(ipv4_loopback)?;

    handle.set_proposed_ipv6_only_override(Some(false));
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

#[cfg(any(target_os = "linux", windows))]
#[tokio::test]
async fn forced_prospective_override_does_not_affect_native_probe() -> TestResult {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    use crate::actor::relay_server::{
        Ipv6WildcardMode, probe_proposed_ipv6_wildcard_mode, probe_proposed_ipv6_wildcard_mode_with,
    };

    let probe_addr: SocketAddr = (Ipv6Addr::UNSPECIFIED, 8443).into();
    let native_mode = probe_proposed_ipv6_wildcard_mode(probe_addr)
        .ok_or("native IPv6 wildcard probe unavailable")?;
    let forced_only_v6 = native_mode == Ipv6WildcardMode::DualStack;

    let initial_v4: SocketAddr = (Ipv4Addr::LOCALHOST, 0).into();
    let (_state_forced, runtime_forced, space_forced, transport_forced, bound_forced) =
        setup_tls_relay("forced-override-isolated-a", initial_v4).await?;
    let (_state_native, runtime_native, space_native, transport_native, bound_native) =
        setup_tls_relay("forced-override-isolated-b", initial_v4).await?;
    let handle_forced = runtime_forced.handle();
    let handle_native = runtime_native.handle();
    handle_forced.set_proposed_ipv6_only_override(Some(forced_only_v6));

    assert_eq!(
        probe_proposed_ipv6_wildcard_mode(probe_addr),
        Some(native_mode)
    );
    assert_eq!(
        probe_proposed_ipv6_wildcard_mode_with(probe_addr, Some(forced_only_v6)),
        Some(Ipv6WildcardMode::from_only_v6(forced_only_v6))
    );

    let wildcard_forced: SocketAddr = (Ipv6Addr::UNSPECIFIED, bound_forced.port()).into();
    let wildcard_native: SocketAddr = (Ipv6Addr::UNSPECIFIED, bound_native.port()).into();
    if native_mode == Ipv6WildcardMode::DualStack {
        let (forced_res, native_res) = tokio::join!(
            handle_forced.set_relay_configuration(native_tls_config(
                space_forced,
                wildcard_forced,
                transport_forced,
            )),
            handle_native.set_relay_configuration(native_tls_config(
                space_native,
                wildcard_native,
                transport_native,
            )),
        );
        assert!(forced_res.is_err());
        native_res?;
        assert_relay_state(&handle_forced, (bound_forced, initial_v4), true).await?;
        assert_relay_state(&handle_native, (wildcard_native, wildcard_native), false).await?;
    } else {
        let occupied_v6 = {
            let socket = tokio::net::TcpSocket::new_v6()?;
            rustix::net::sockopt::set_ipv6_v6only(&socket, true)?;
            socket.bind(wildcard_native)?;
            socket.listen(1024)?
        };
        let (forced_res, native_res) = tokio::join!(
            handle_forced.set_relay_configuration(native_tls_config(
                space_forced,
                wildcard_forced,
                transport_forced,
            )),
            handle_native.set_relay_configuration(native_tls_config(
                space_native,
                wildcard_native,
                transport_native,
            )),
        );
        forced_res?;
        assert!(native_res.is_err());
        assert_relay_state(&handle_forced, (wildcard_forced, wildcard_forced), false).await?;
        assert_relay_state(&handle_native, (bound_native, initial_v4), true).await?;
        drop(occupied_v6);
    }

    runtime_forced.shutdown().await?;
    runtime_native.shutdown().await?;
    Ok(())
}

#[cfg(any(target_os = "linux", windows))]
#[tokio::test]
async fn ambiguous_ipv6_wildcard_probes_keep_working_relay_when_ipv4_replacement_fails()
-> TestResult {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    let (state, _config, runtime, space) =
        super::same_port_deactivation::setup_space("ambiguous-wildcard-probes").await?;
    let transport = super::tls_retry::write_tls_fixture(&state)?;
    let handle = runtime.handle();
    let ipv6_wildcard: SocketAddr = (Ipv6Addr::UNSPECIFIED, 0).into();
    handle.set_relay_ipv6_only_probes(Some(crate::actor::maintenance::RelayIpv6Probes {
        before: Some(true),
        after: Some(false),
    }));
    handle
        .set_relay_configuration(native_tls_config(space, ipv6_wildcard, transport.clone()))
        .await?;
    let bound = handle
        .relay_status()
        .await?
        .private_listen_addr
        .ok_or("missing bound private listener")?;
    let ipv4_loopback: SocketAddr = (Ipv4Addr::LOCALHOST, bound.port()).into();
    let occupied_v4 = match std::net::TcpListener::bind(ipv4_loopback) {
        Ok(listener) => Some(listener),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => None,
        Err(error) => return Err(error.into()),
    };

    assert!(
        handle
            .set_relay_configuration(native_tls_config(space, ipv4_loopback, transport.clone()))
            .await
            .is_err()
    );
    assert_relay_state(&handle, (bound, ipv6_wildcard), true).await?;
    drop(tokio::net::TcpStream::connect((Ipv6Addr::LOCALHOST, bound.port())).await?);

    if let Some(occupied_v4) = occupied_v4 {
        drop(occupied_v4);
        handle
            .set_relay_configuration(native_tls_config(space, ipv4_loopback, transport))
            .await?;
        assert_relay_state(&handle, (ipv4_loopback, ipv4_loopback), false).await?;
    }

    runtime.shutdown().await?;
    Ok(())
}
