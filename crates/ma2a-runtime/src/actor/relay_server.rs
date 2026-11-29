//! Durable relay configuration is desired state; the server owns its applied configuration.
mod overlap;

use super::Actor;
use crate::error::{RuntimeError, RuntimeErrorKind};
use ma2a_net::{
    PrivateRelayAccess, PrivateRelayProviderConfig, PrivateRelayServer, RuntimeRelayConfiguration,
};
#[cfg(all(test, target_os = "linux"))]
pub(crate) use overlap::find_bindable_link_local_pair;
#[cfg(all(test, any(target_os = "linux", windows)))]
pub(crate) use overlap::probe_proposed_ipv6_wildcard_mode_with;
pub(crate) use overlap::{
    Ipv6WildcardMode, ListenerEndpoint, ipv6_wildcard_mode, listeners_conflict,
    probe_proposed_ipv6_wildcard_mode,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PrivateRelayApply {
    #[default]
    IfChanged,
    Reload,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayCompletion {
    Pending(PrivateRelayApply),
    ShutdownFailed,
}

impl Actor {
    pub(super) async fn relay_runtime_status(
        &self,
    ) -> Result<super::RelayRuntimeStatus, RuntimeError> {
        let desired = self.store.relay_configuration_committed().await?;
        let revision = desired.revision();
        self.relay_status_for(desired.into_value(), revision)
    }

    pub(super) fn relay_status_for(
        &self,
        configuration: ma2a_store::RelayConfiguration,
        revision: u64,
    ) -> Result<super::RelayRuntimeStatus, RuntimeError> {
        let desired = RuntimeRelayConfiguration::try_from(configuration.clone())
            .map_err(|_| RuntimeError::new(RuntimeErrorKind::Control))?;
        let applied = self
            .private_relay_server
            .as_ref()
            .map(PrivateRelayServer::configuration);
        let convergence_pending =
            self.maintenance.relay_configuration.is_some() || applied != desired.private_provider();
        Ok(super::RelayRuntimeStatus {
            revision,
            configuration,
            applied_private: self
                .private_relay_server
                .as_ref()
                .map(|server| server.configuration().clone()),
            convergence_pending,
            private_listen_addr: self
                .private_relay_server
                .as_ref()
                .map(PrivateRelayServer::listen_addr),
            public_relay_online: self.state.relay.public_relay_online(),
        })
    }

    pub(super) async fn apply_private_relay(
        &mut self,
        desired: Option<&PrivateRelayProviderConfig>,
        (mode, preloaded_tls): (PrivateRelayApply, Option<ma2a_net::LoadedRelayTls>),
    ) -> Result<(), RuntimeError> {
        let was_running = self.private_relay_server.is_some();
        let result = self
            .apply_private_relay_inner(desired, (mode, preloaded_tls))
            .await;
        if self.private_relay_server.is_some() != was_running {
            self.view_sequence = self.view_sequence.saturating_add(1);
        }
        result
    }

    async fn apply_private_relay_inner(
        &mut self,
        desired: Option<&PrivateRelayProviderConfig>,
        (mode, preloaded_tls): (PrivateRelayApply, Option<ma2a_net::LoadedRelayTls>),
    ) -> Result<(), RuntimeError> {
        let applied = self
            .private_relay_server
            .as_ref()
            .map(PrivateRelayServer::configuration);
        if applied == desired && mode == PrivateRelayApply::IfChanged {
            return Ok(());
        }
        // A conflicting listener must release the current socket first.
        // Non-conflicting listeners can prepare the replacement while the old server serves.
        let conflicts =
            self.private_relay_server
                .as_ref()
                .zip(desired)
                .is_some_and(|(old, new)| {
                    let bound = ListenerEndpoint::new(
                        old.listen_addr(),
                        old.listener_ipv6_only().map(Ipv6WildcardMode::from_only_v6),
                    );
                    #[cfg(all(test, any(target_os = "linux", windows)))]
                    let proposed_mode = probe_proposed_ipv6_wildcard_mode_with(
                        new.listen_addr(),
                        *self
                            .maintenance
                            .proposed_ipv6_only_override
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    );
                    #[cfg(not(all(test, any(target_os = "linux", windows))))]
                    let proposed_mode = probe_proposed_ipv6_wildcard_mode(new.listen_addr());
                    let proposed = ListenerEndpoint::new(new.listen_addr(), proposed_mode);
                    listeners_conflict(bound, proposed)
                });
        if conflicts || desired.is_none() {
            self.stop_private_relay().await?;
        }
        let replacement = match desired {
            Some(provider) => Some(self.spawn_private_relay(provider, preloaded_tls).await?),
            None => None,
        };
        if let Err(error) = self.stop_private_relay().await {
            if let Some(server) = replacement {
                let _shutdown = server.shutdown().await;
            }
            return Err(error);
        }
        self.private_relay_server = replacement;
        Ok(())
    }

    async fn spawn_private_relay(
        &self,
        provider: &PrivateRelayProviderConfig,
        preloaded_tls: Option<ma2a_net::LoadedRelayTls>,
    ) -> Result<PrivateRelayServer, RuntimeError> {
        #[cfg(test)]
        self.maintenance
            .check(super::maintenance::FaultPoint::PrivateRelayStart)?;
        let access = PrivateRelayAccess::new(self.state.endpoint_id, provider.served_spaces());
        access.replace_from_spaces(
            &self
                .store
                .relay_authorizations(self.state.endpoint_id)
                .await?,
        );
        #[cfg(all(test, any(target_os = "linux", windows)))]
        let spawned = {
            let probes = *self
                .maintenance
                .relay_ipv6_only_probes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match probes {
                Some(probes) => {
                    PrivateRelayServer::spawn_with_probes_for_test(
                        provider,
                        access,
                        (preloaded_tls, (probes.before, probes.after)),
                    )
                    .await
                }
                None => PrivateRelayServer::spawn_with_tls(provider, access, preloaded_tls).await,
            }
        };
        #[cfg(not(all(test, any(target_os = "linux", windows))))]
        let spawned = PrivateRelayServer::spawn_with_tls(provider, access, preloaded_tls).await;
        spawned.map_err(|error| RuntimeError::new(RuntimeErrorKind::PrivateRelay(error)))
    }

    async fn stop_private_relay(&mut self) -> Result<(), RuntimeError> {
        let Some(server) = self.private_relay_server.take() else {
            return Ok(());
        };
        let stopped = server
            .shutdown()
            .await
            .map_err(|_| RuntimeError::new(RuntimeErrorKind::Shutdown));
        #[cfg(test)]
        let stopped = stopped.and_then(|()| {
            self.maintenance
                .check(super::maintenance::FaultPoint::PrivateRelayShutdown)
        });
        if stopped.is_err() {
            self.maintenance.relay_configuration = Some(RelayCompletion::ShutdownFailed);
        }
        stopped
    }
}
