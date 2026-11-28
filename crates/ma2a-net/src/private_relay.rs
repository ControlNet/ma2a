use std::{
    error::Error,
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
};

use iroh_relay::server::{
    CertConfig, RelayConfig, Server, ServerConfig, TlsConfig, clients::Clients,
};
use ma2a_core::SpaceAuthorizationView;

use crate::{
    LoadedRelayTls, PrivateRelayAccess, PrivateRelayProviderConfig, PrivateRelayTransport,
    RelayTlsError, relay_access::PendingDisconnects,
};

/// Running private Iroh relay hosted by the Runtime process.
#[derive(Debug)]
pub struct PrivateRelayServer {
    configuration: PrivateRelayProviderConfig,
    server: Server,
    access: PrivateRelayAccess,
    clients: Clients,
    listen_addr: SocketAddr,
    ipv6_only: Option<bool>,
    native_tls: bool,
    pending_disconnects: PendingDisconnects,
}

impl PrivateRelayServer {
    /// Starts the configured private relay with current membership admission.
    ///
    /// # Errors
    /// Returns [`PrivateRelayServerError`] when TLS loading or relay startup fails closed.
    pub async fn spawn(
        config: &PrivateRelayProviderConfig,
        access: PrivateRelayAccess,
    ) -> Result<Self, PrivateRelayServerError> {
        Self::spawn_with_tls(config, access, None).await
    }

    /// Starts the configured private relay, using preloaded native TLS material when provided.
    ///
    /// # Errors
    /// Returns [`PrivateRelayServerError`] when TLS loading or relay startup fails closed.
    pub async fn spawn_with_tls(
        config: &PrivateRelayProviderConfig,
        access: PrivateRelayAccess,
        preloaded_tls: Option<LoadedRelayTls>,
    ) -> Result<Self, PrivateRelayServerError> {
        Self::spawn_with_tls_and_probes(
            config,
            access,
            (
                preloaded_tls,
                (probe_ipv6_wildcard_only_v6, probe_ipv6_wildcard_only_v6),
            ),
        )
        .await
    }

    #[doc(hidden)]
    /// Test-only entrypoint with explicit before/after IPv6-only probes.
    ///
    /// # Errors
    /// Returns [`PrivateRelayServerError`] when TLS loading or relay startup fails closed.
    pub async fn spawn_with_probes_for_test(
        config: &PrivateRelayProviderConfig,
        access: PrivateRelayAccess,
        (preloaded_tls, (before, after)): (Option<LoadedRelayTls>, (Option<bool>, Option<bool>)),
    ) -> Result<Self, PrivateRelayServerError> {
        Self::spawn_with_tls_and_probes(config, access, (preloaded_tls, (|| before, || after)))
            .await
    }

    async fn spawn_with_tls_and_probes<B, A>(
        config: &PrivateRelayProviderConfig,
        access: PrivateRelayAccess,
        (preloaded_tls, (probe_before, probe_after)): (Option<LoadedRelayTls>, (B, A)),
    ) -> Result<Self, PrivateRelayServerError>
    where
        B: FnOnce() -> Option<bool>,
        A: FnOnce() -> Option<bool>,
    {
        let bind_addr = canonical_socket_addr(config.listen_addr());
        let (relay, native_tls) = match config.transport() {
            PrivateRelayTransport::NativeTls(tls) => {
                let server_config = match preloaded_tls {
                    Some(loaded) => loaded.into_server_config(),
                    None => tls
                        .load_tls_async()
                        .await
                        .map_err(PrivateRelayServerError::Tls)?
                        .into_server_config(),
                };
                // Iroh also binds a plain HTTP listener for its captive-portal check; nothing
                // uses it, so it stays on loopback instead of beside the TLS listener.
                let loopback: IpAddr = if bind_addr.is_ipv4() {
                    Ipv4Addr::LOCALHOST.into()
                } else {
                    Ipv6Addr::LOCALHOST.into()
                };
                let mut relay = RelayConfig::new((loopback, 0));
                relay.tls = Some(TlsConfig::new(
                    bind_addr,
                    CertConfig::Manual { server_config },
                ));
                (relay, true)
            }
            PrivateRelayTransport::ExternalTlsTermination => (RelayConfig::new(bind_addr), false),
        };
        let mut relay = relay;
        relay.access = Arc::new(access.clone());
        let mut server_config = ServerConfig::default();
        server_config.relay = Some(relay);
        let wildcard_v6 = matches!(bind_addr.ip(), IpAddr::V6(v6) if v6.is_unspecified());
        let before_only_v6 = if wildcard_v6 { probe_before() } else { None };
        let server = Server::spawn(server_config)
            .await
            .map_err(PrivateRelayServerError::Spawn)?;
        let clients = server
            .relay_service()
            .ok_or(PrivateRelayServerError::MissingRelayService)?
            .clients()
            .clone();
        let listen_addr = if native_tls {
            server.https_addr()
        } else {
            server.http_addr()
        }
        .ok_or(PrivateRelayServerError::MissingListener)?;
        let ipv6_only = wildcard_v6
            .then(|| resolve_ipv6_wildcard_only_v6(before_only_v6, probe_after()))
            .flatten();
        let pending_disconnects = PendingDisconnects::spawn(access.clone(), clients.clone());
        Ok(Self {
            configuration: config.clone(),
            server,
            access,
            clients,
            listen_addr,
            ipv6_only,
            native_tls,
            pending_disconnects,
        })
    }

    /// Returns the provider configuration applied to this running instance.
    pub const fn configuration(&self) -> &PrivateRelayProviderConfig {
        &self.configuration
    }

    /// Returns the actual relay listener address.
    pub const fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Returns the bound `IPV6_V6ONLY` mode when listening on the native IPv6 wildcard (`[::]`).
    pub const fn listener_ipv6_only(&self) -> Option<bool> {
        self.ipv6_only
    }

    /// Returns whether the embedded relay terminates TLS itself.
    pub const fn uses_native_tls(&self) -> bool {
        self.native_tls
    }

    /// Applies coherent authorization state and disconnects sessions losing all eligibility.
    pub fn replace_from_spaces(&self, authorizations: &[SpaceAuthorizationView]) {
        crate::relay_access::apply_space_authorizations(
            (&self.access, &self.clients, &self.pending_disconnects),
            authorizations,
        );
    }

    /// Gracefully stops the relay and all admitted connections.
    ///
    /// # Errors
    /// Returns [`PrivateRelayServerError`] when the relay supervisor fails.
    pub async fn shutdown(self) -> Result<(), PrivateRelayServerError> {
        self.pending_disconnects.shutdown().await;
        self.server
            .shutdown()
            .await
            .map_err(PrivateRelayServerError::Supervisor)
    }
}

/// Normalizes IPv4-mapped IPv6 socket addresses to IPv4 while preserving native IPv6 scope and flow info.
pub const fn canonical_socket_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), v6.port()),
            None => SocketAddr::V6(v6),
        },
        SocketAddr::V4(_) => addr,
    }
}

const fn resolve_ipv6_wildcard_only_v6(before: Option<bool>, after: Option<bool>) -> Option<bool> {
    match (before, after) {
        (Some(before), Some(after)) if before == after => Some(before),
        _ => None,
    }
}

fn probe_ipv6_wildcard_only_v6() -> Option<bool> {
    let socket = tokio::net::TcpSocket::new_v6().ok()?;
    rustix::net::sockopt::ipv6_v6only(&socket).ok()
}

/// Private relay startup or lifecycle failure.
#[derive(Debug)]
#[non_exhaustive]
pub enum PrivateRelayServerError {
    /// Native TLS material failed validation.
    Tls(RelayTlsError),
    /// Iroh relay server startup failed.
    Spawn(iroh_relay::server::SpawnError),
    /// Iroh relay supervisor failed during shutdown.
    Supervisor(iroh_relay::server::SupervisorError),
    /// Iroh started without exposing the requested listener.
    MissingListener,
    /// Iroh started without the configured relay service.
    MissingRelayService,
}

impl fmt::Display for PrivateRelayServerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tls(error) => write!(formatter, "private relay TLS rejected: {error}"),
            Self::Spawn(error) => {
                write!(formatter, "private relay server failed to start: {error}")
            }
            Self::Supervisor(error) => {
                write!(formatter, "private relay supervisor failed: {error}")
            }
            Self::MissingListener => formatter.write_str("private relay listener was not created"),
            Self::MissingRelayService => {
                formatter.write_str("private relay service was not created")
            }
        }
    }
}

impl Error for PrivateRelayServerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Tls(error) => Some(error),
            Self::Spawn(error) => Some(error),
            Self::Supervisor(error) => Some(error),
            Self::MissingListener | Self::MissingRelayService => None,
        }
    }
}

impl PrivateRelayServerError {
    /// Reports only recognized temporary listener or TLS material failures that can heal on reconciliation.
    pub fn is_retryable_configuration(&self) -> bool {
        match self {
            Self::Tls(error) => matches!(
                error,
                RelayTlsError::CertificateFile
                    | RelayTlsError::PrivateKeyFile
                    | RelayTlsError::InsecurePrivateKeyPermissions
                    | RelayTlsError::InvalidCertificate
                    | RelayTlsError::CertificateNotCurrent
                    | RelayTlsError::InvalidPrivateKey
                    | RelayTlsError::KeyMismatch
            ),
            Self::Spawn(error) => {
                let kind = match error {
                    iroh_relay::server::SpawnError::BindTcpListener { source, .. }
                    | iroh_relay::server::SpawnError::BindTlsListener { source, .. } => {
                        source.kind()
                    }
                    _ => return false,
                };
                matches!(
                    kind,
                    std::io::ErrorKind::AddrInUse
                        | std::io::ErrorKind::AddrNotAvailable
                        | std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::WouldBlock
                )
            }
            Self::Supervisor(_) | Self::MissingListener | Self::MissingRelayService => false,
        }
    }
}

#[cfg(test)]
#[path = "private_relay_test.rs"]
mod tests;
