mod socket;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use ma2a_core::ProtocolError;
use socket::{ManagedWebServer, prepare_listeners};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::{WebAuthService, WebRuntimeDependencies};
use crate::{
    actor::relay_server::{
        Ipv6WildcardMode, ListenerEndpoint, ipv6_wildcard_mode, listeners_conflict,
    },
    api::UiStatusView,
};

/// Daemon-owned Web UI service. New instances are always stopped.
#[derive(Clone, Debug)]
pub struct WebLifecycle {
    auth: WebAuthService,
    dependencies: WebRuntimeDependencies,
    running: Arc<Mutex<Option<RunningWeb>>>,
    #[cfg(test)]
    forced_only_v6: Arc<std::sync::Mutex<Option<bool>>>,
}

#[derive(Debug)]
struct RunningWeb {
    address: SocketAddr,
    ipv6_wildcard: Option<Ipv6WildcardMode>,
    cancellation: CancellationToken,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl RunningWeb {
    const fn endpoint(&self) -> ListenerEndpoint {
        ListenerEndpoint::new(self.address, self.ipv6_wildcard)
    }
}

impl Drop for RunningWeb {
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.task.abort();
    }
}

impl WebLifecycle {
    /// Creates an explicitly controlled UI service without opening a listener.
    pub fn new(auth: WebAuthService, dependencies: WebRuntimeDependencies) -> Self {
        Self {
            auth,
            dependencies,
            running: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            forced_only_v6: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Starts or restarts the UI, returning only after the listener is bound.
    ///
    /// # Errors
    /// Returns invalid input for scoped IPv6 hosts, conflict before password
    /// initialization, or unavailable when the requested host cannot be resolved
    /// or its socket cannot be bound.
    pub async fn start(&self, host: &str, port: u16) -> Result<UiStatusView, ProtocolError> {
        if crate::api::is_scoped_ipv6_host(host) {
            return Err(ProtocolError::INVALID_INPUT);
        }
        let mut running = self.running.lock().await;
        if self
            .auth
            .setup_required()
            .await
            .map_err(|_| ProtocolError::INTERNAL)?
        {
            return Err(ProtocolError::CONFLICT);
        }
        let addresses: Vec<_> = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tokio::net::lookup_host((host, port)),
        )
        .await
        .map_err(|_| ProtocolError::UNAVAILABLE)?
        .map_err(|_| ProtocolError::UNAVAILABLE)?
        .map(ma2a_net::canonical_socket_addr)
        .filter(|address| !matches!(address, SocketAddr::V6(v6) if v6.scope_id() != 0))
        .collect();
        #[cfg(test)]
        let forced_only_v6 = *self
            .forced_only_v6
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        #[cfg(not(test))]
        let forced_only_v6 = None;
        let prepared = prepare_listeners(&addresses, forced_only_v6)
            .map_err(|_| ProtocolError::UNAVAILABLE)?;
        // Reusing the same socket requires releasing the old listener first.
        // A different requested socket can be bound before stopping the old service.
        if running.as_ref().is_some_and(|web| {
            let bound = web.endpoint();
            prepared
                .iter()
                .any(|candidate| listeners_conflict(bound, candidate.endpoint()))
        }) {
            stop_running(&mut running).await;
        }
        let server = ManagedWebServer::bind_at(self.dependencies.clone(), host, prepared)
            .map_err(|_| ProtocolError::UNAVAILABLE)?;
        let address = server
            .listener
            .local_addr()
            .map_err(|_| ProtocolError::INTERNAL)?;
        let ipv6_wildcard = ipv6_wildcard_mode(address, &server.listener);
        stop_running(&mut running).await;
        let cancellation = CancellationToken::new();
        let task = tokio::spawn(server.serve(cancellation.clone()));
        *running = Some(RunningWeb {
            address,
            ipv6_wildcard,
            cancellation,
            task,
        });
        drop(running);
        Ok(UiStatusView::new(Some(address)))
    }

    /// Stops HTTP connections and listeners without stopping the Endpoint.
    pub async fn stop(&self) -> UiStatusView {
        let mut running = self.running.lock().await;
        stop_running(&mut running).await;
        UiStatusView::new(None)
    }

    /// Reports the live task and its actual listener URL.
    pub async fn status(&self) -> UiStatusView {
        let running = self.running.lock().await;
        UiStatusView::new(
            running
                .as_ref()
                .filter(|web| !web.task.is_finished())
                .map(|web| web.address),
        )
    }
}

async fn stop_running(running: &mut Option<RunningWeb>) {
    if let Some(mut web) = running.take() {
        web.cancellation.cancel();
        let _result = (&mut web.task).await;
    }
}

/// Serves `router` on `listener` until `stop`: at most 64 connections at once, each with
/// 10 seconds to send its request headers.
///
/// A stop shuts every connection down gracefully: an idle keep-alive connection closes at
/// once, and one with a request in flight closes after its response. Every connection task is
/// owned, so a stop also closes SSE and incomplete requests: after `grace` for them to finish,
/// the rest are aborted.
pub async fn serve_connections(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    (stop, grace): (CancellationToken, Duration),
) {
    const MAX_WEB_CONNECTIONS: usize = 64;
    const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

    let permits = Arc::new(tokio::sync::Semaphore::new(MAX_WEB_CONNECTIONS));
    let mut connections = tokio::task::JoinSet::new();
    loop {
        while connections.try_join_next().is_some() {}
        let permit = tokio::select! {
            biased;
            () = stop.cancelled() => break,
            permit = Arc::clone(&permits).acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };
        let accepted = tokio::select! {
            biased;
            () = stop.cancelled() => break,
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, peer)) = accepted else {
            drop(permit);
            tokio::time::sleep(Duration::from_millis(25)).await;
            continue;
        };
        let router = router
            .clone()
            .layer(axum::Extension(axum::extract::ConnectInfo(peer)));
        let stop = stop.clone();
        connections.spawn(async move {
            let _permit = permit;
            let mut builder =
                hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                    .http1_only();
            builder
                .http1()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT);
            let connection = builder.serve_connection(
                hyper_util::rt::TokioIo::new(stream),
                hyper_util::service::TowerToHyperService::new(router),
            );
            tokio::pin!(connection);
            tokio::select! {
                _served = connection.as_mut() => return,
                () = stop.cancelled() => connection.as_mut().graceful_shutdown(),
            }
            let _result = connection.await;
        });
    }
    drop(listener);
    let _drained = tokio::time::timeout(grace, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    connections.abort_all();
    while connections.join_next().await.is_some() {}
}

#[cfg(test)]
#[path = "lifecycle_test.rs"]
mod tests;
