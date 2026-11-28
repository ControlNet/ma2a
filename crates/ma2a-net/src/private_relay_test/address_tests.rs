use std::net::Ipv4Addr;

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
