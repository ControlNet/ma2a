use std::{net::SocketAddr, sync::Arc};

use tokio_util::sync::CancellationToken;

use super::super::{WebRuntimeDependencies, WebServerConfig};
use crate::actor::relay_server::{Ipv6WildcardMode, ListenerEndpoint, ipv6_wildcard_mode};

pub(super) struct PreparedListener {
    pub(super) addr: SocketAddr,
    socket: tokio::net::TcpSocket,
    pub(super) ipv6_wildcard: Option<Ipv6WildcardMode>,
}

impl PreparedListener {
    pub(super) const fn endpoint(&self) -> ListenerEndpoint {
        ListenerEndpoint::new(self.addr, self.ipv6_wildcard)
    }
}

pub(super) fn prepare_listeners(
    addresses: &[SocketAddr],
    forced_only_v6: Option<bool>,
) -> std::io::Result<Vec<PreparedListener>> {
    let mut prepared = Vec::with_capacity(addresses.len());
    let mut last_err = None;
    for &addr in addresses {
        let socket = if addr.is_ipv4() {
            tokio::net::TcpSocket::new_v4()
        } else {
            tokio::net::TcpSocket::new_v6()
        };
        let socket = match socket {
            Ok(socket) => socket,
            Err(err) => {
                last_err = Some(err);
                continue;
            }
        };
        #[cfg(unix)]
        if let Err(err) = socket.set_reuseaddr(true) {
            last_err = Some(err);
            continue;
        }
        if let Some(only_v6) = forced_only_v6
            && addr.is_ipv6()
            && let Err(err) = rustix::net::sockopt::set_ipv6_v6only(&socket, only_v6)
        {
            last_err = Some(err.into());
            continue;
        }
        let ipv6_wildcard = ipv6_wildcard_mode(addr, &socket);
        prepared.push(PreparedListener {
            addr,
            socket,
            ipv6_wildcard,
        });
    }
    if prepared.is_empty() {
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "no socket addresses")
        }))
    } else {
        Ok(prepared)
    }
}

pub(super) struct ManagedWebServer {
    pub(super) listener: tokio::net::TcpListener,
    router: axum::Router,
}

impl ManagedWebServer {
    pub(super) fn bind_at(
        dependencies: WebRuntimeDependencies,
        host: &str,
        prepared: Vec<PreparedListener>,
    ) -> std::io::Result<Self> {
        let mut last_err = None;
        let mut bound = None;
        for candidate in prepared {
            match candidate
                .socket
                .bind(candidate.addr)
                .and_then(|()| candidate.socket.listen(1024))
            {
                Ok(listener) => {
                    bound = Some(listener);
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        let listener = bound.ok_or_else(|| {
            last_err.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "no socket addresses")
            })
        })?;
        let address = listener.local_addr()?;
        let config = WebServerConfig {
            binding: Some(Arc::new(super::super::router::WebBinding {
                host: host.to_owned(),
                address,
            })),
            ..WebServerConfig::default()
        };
        Ok(Self {
            listener,
            router: super::super::build_runtime_router(dependencies, config, address.port()),
        })
    }

    pub(super) async fn serve(self, cancellation: CancellationToken) -> std::io::Result<()> {
        super::serve_connections(
            self.listener,
            self.router,
            (cancellation, std::time::Duration::ZERO),
        )
        .await;
        Ok(())
    }
}
