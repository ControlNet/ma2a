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

#[tokio::test]
async fn mismatched_ipv6_wildcard_probes_do_not_infer_dual_stack_from_ipv4_occupant() -> TestResult
{
    let directory = std::env::temp_dir().join(format!(
        "ma2a-private-relay-mismatched-probes-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory)?;
    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])?;
    let (cert_path, key_path) = (directory.join("cert.pem"), directory.join("key.pem"));
    std::fs::write(&cert_path, generated.cert.pem())?;
    std::fs::write(&key_path, generated.signing_key.serialize_pem())?;
    ma2a_store::protect_private_file(&key_path, "test relay key")?;
    let space = ma2a_core::SpaceId::derive(b"private-relay-mismatched-probes");
    let config = PrivateRelayProviderConfig::new(
        PrivateRelayProviderLocation::new(
            (Ipv6Addr::UNSPECIFIED, 0).into(),
            "https://localhost".parse::<RelayUrl>()?,
        ),
        vec![space],
        PrivateRelayTransport::NativeTls(crate::NativeRelayTlsConfig::new(cert_path, key_path)),
    )?;
    let access =
        PrivateRelayAccess::new(SecretKey::from_bytes(&[0x79; 32]).public().into(), &[space]);

    let server = PrivateRelayServer::spawn_with_probes_for_test(
        &config,
        access,
        (None, (Some(true), Some(false))),
    )
    .await?;
    assert_eq!(server.listener_ipv6_only(), None);
    server.shutdown().await?;
    let _cleanup = std::fs::remove_dir_all(&directory);
    Ok(())
}
