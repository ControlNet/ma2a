use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};

use iroh_base::{RelayUrl, SecretKey};

use crate::{
    PrivateRelayAccess, PrivateRelayProviderConfig, PrivateRelayProviderLocation,
    PrivateRelayServer, PrivateRelayTransport,
};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
async fn external_tls_accepts_mapped_ipv4_loopback_and_rejects_non_loopback() -> TestResult {
    let space = ma2a_core::SpaceId::derive(b"private-relay-mapped-external-tls");
    let url = "https://relay.example.invalid".parse::<RelayUrl>()?;
    let rejected = PrivateRelayProviderConfig::new(
        PrivateRelayProviderLocation::new("[::ffff:192.0.2.1]:8443".parse()?, url.clone()),
        vec![space],
        PrivateRelayTransport::ExternalTlsTermination,
    );
    assert_eq!(
        rejected,
        Err(crate::RelayConfigError::ExternalListenerMustBeLoopback)
    );

    let config = PrivateRelayProviderConfig::new(
        PrivateRelayProviderLocation::new("[::ffff:127.0.0.1]:0".parse()?, url),
        vec![space],
        PrivateRelayTransport::ExternalTlsTermination,
    )?;
    let access =
        PrivateRelayAccess::new(SecretKey::from_bytes(&[0x78; 32]).public().into(), &[space]);
    let server = PrivateRelayServer::spawn(&config, access).await?;
    assert_eq!(
        server.listen_addr().ip(),
        std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)
    );
    server.shutdown().await?;
    Ok(())
}

#[test]
fn canonical_socket_addr_preserves_native_ipv6_scope_and_flow_info() -> TestResult {
    let scoped = SocketAddr::V6(SocketAddrV6::new(
        "fe80::1234".parse::<Ipv6Addr>()?,
        8443,
        0x1_2345,
        7,
    ));
    assert_eq!(super::super::canonical_socket_addr(scoped), scoped);

    let mapped_loopback: SocketAddr = "[::ffff:127.0.0.1]:8443".parse()?;
    assert_eq!(
        super::super::canonical_socket_addr(mapped_loopback),
        SocketAddr::from((Ipv4Addr::LOCALHOST, 8443))
    );

    let mapped_wildcard: SocketAddr = "[::ffff:0.0.0.0]:8443".parse()?;
    assert_eq!(
        super::super::canonical_socket_addr(mapped_wildcard),
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8443))
    );

    let ipv4: SocketAddr = "127.0.0.1:8443".parse()?;
    assert_eq!(super::super::canonical_socket_addr(ipv4), ipv4);
    Ok(())
}
