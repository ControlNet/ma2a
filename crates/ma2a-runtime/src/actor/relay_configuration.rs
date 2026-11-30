use ma2a_net::{PrivateRelayServer, RuntimeRelayConfiguration};

use super::{
    Actor,
    relay_server::{PrivateRelayApply, RelayCompletion},
};
use crate::error::{RuntimeError, RuntimeErrorKind};

/// Independent half of [`ma2a_store::RelayConfiguration`] applied inside the actor loop.
#[derive(Clone, Debug)]
pub(crate) enum RelayConfigurationPart {
    Private {
        enabled: bool,
        listener_address: Option<String>,
        private_relay_url: Option<String>,
        served_spaces: Vec<ma2a_core::SpaceId>,
        transport: Option<ma2a_store::RelayTransportConfiguration>,
    },
    Public {
        enabled: bool,
        urls: Vec<String>,
    },
}

impl RelayConfigurationPart {
    pub(crate) fn apply(
        self,
        mut configuration: ma2a_store::RelayConfiguration,
    ) -> ma2a_store::RelayConfiguration {
        match self {
            Self::Private {
                enabled,
                listener_address,
                private_relay_url,
                served_spaces,
                transport,
            } => {
                configuration.private_provider_enabled = enabled;
                configuration.listener_address = listener_address;
                configuration.private_relay_url = private_relay_url;
                configuration.served_spaces = served_spaces;
                configuration.transport = transport;
            }
            Self::Public { enabled, urls } => {
                configuration.public_fallback_enabled = enabled;
                configuration.public_relay_urls = urls;
            }
        }
        configuration
    }

    pub(crate) fn into_standalone(self) -> ma2a_store::RelayConfiguration {
        self.apply(ma2a_store::RelayConfiguration {
            public_fallback_enabled: false,
            public_relay_urls: Vec::new(),
            private_provider_enabled: false,
            listener_address: None,
            private_relay_url: None,
            served_spaces: Vec::new(),
            transport: None,
        })
    }
}

impl Actor {
    pub(super) async fn set_relay_configuration(
        &mut self,
        part: RelayConfigurationPart,
        mode: PrivateRelayApply,
    ) -> Result<ma2a_store::Committed<super::RelayRuntimeStatus>, RuntimeError> {
        let current = self
            .store
            .relay_configuration()
            .await
            .map_err(RuntimeError::into_pre_commit_store)?;
        let configuration = part.apply(current.clone());
        let runtime = RuntimeRelayConfiguration::try_from(configuration.clone())
            .map_err(|_| RuntimeError::new(RuntimeErrorKind::Control))?;
        let private_changed = mode == PrivateRelayApply::Reload
            || !same_private_configuration(&current, &configuration);
        let preloaded_tls = if private_changed {
            load_native_tls(runtime.private_provider()).await?
        } else {
            None
        };
        let revision = self
            .store
            .set_relay_configuration(configuration.clone())
            .await?;
        self.state.revision = self.state.revision.max(revision);
        if private_changed {
            let clear_published = mode == PrivateRelayApply::Reload
                || self
                    .private_relay_server
                    .as_ref()
                    .map(PrivateRelayServer::configuration)
                    != runtime.private_provider();
            if clear_published {
                self.maintenance.published_relay.clear();
            }
            self.maintenance.relay_configuration = Some(RelayCompletion::Pending(mode));
            self.reconcile_desired_relay(runtime, (mode, preloaded_tls))
                .await
                .map_err(|error| error.after_commit(revision))?;
        } else {
            if self.private_relay_server.is_some()
                && self.maintenance.relay_configuration.is_none()
                && let Err(error) = self.refresh_local_relay_publication().await
            {
                if error.is_deferred_publication() {
                    Self::absorb_background("relay configuration publication", Err(error))
                        .map_err(|err| err.after_commit(revision))?;
                } else {
                    return Err(error.after_commit(revision));
                }
            }
            self.refresh_relay_candidates()
                .await
                .map_err(|error| error.after_commit(revision))?;
            let _receiver_count =
                self.events
                    .send(crate::state::RuntimeEvent::memberships_changed(
                        self.state.revision,
                    ));
        }
        Ok(ma2a_store::Committed::new(
            revision,
            self.relay_status_for(configuration, revision)
                .map_err(|error| error.after_commit(revision))?,
        ))
    }

    pub(crate) async fn reconcile_relay_configuration(&mut self) -> Result<(), RuntimeError> {
        let Some((runtime, mode)) = self.pending_desired_relay().await? else {
            return Ok(());
        };
        self.reconcile_desired_relay(runtime, (mode, None)).await
    }

    async fn pending_desired_relay(
        &self,
    ) -> Result<Option<(RuntimeRelayConfiguration, PrivateRelayApply)>, RuntimeError> {
        let desired = self.store.relay_configuration().await?;
        let runtime = RuntimeRelayConfiguration::try_from(desired)
            .map_err(|_| RuntimeError::new(RuntimeErrorKind::Control))?;
        let Some(mode) = self.pending_relay_mode(runtime.private_provider())? else {
            return Ok(None);
        };
        Ok(Some((runtime, mode)))
    }

    fn pending_relay_mode(
        &self,
        desired: Option<&ma2a_net::PrivateRelayProviderConfig>,
    ) -> Result<Option<PrivateRelayApply>, RuntimeError> {
        let applied = self
            .private_relay_server
            .as_ref()
            .map(PrivateRelayServer::configuration);
        match self.maintenance.relay_configuration {
            Some(RelayCompletion::ShutdownFailed) => {
                Err(RuntimeError::new(RuntimeErrorKind::Shutdown))
            }
            Some(RelayCompletion::Pending(mode)) => Ok(Some(mode)),
            None if applied == desired => Ok(None),
            None => Ok(Some(PrivateRelayApply::IfChanged)),
        }
    }

    async fn reconcile_desired_relay(
        &mut self,
        runtime: RuntimeRelayConfiguration,
        (mode, preloaded_tls): (PrivateRelayApply, Option<ma2a_net::LoadedRelayTls>),
    ) -> Result<(), RuntimeError> {
        self.maintenance.relay_configuration = Some(RelayCompletion::Pending(mode));
        if let Err(error) = self
            .apply_private_relay(runtime.private_provider(), (mode, preloaded_tls))
            .await
        {
            if self.private_relay_server.is_none()
                && self.maintenance.relay_configuration != Some(RelayCompletion::ShutdownFailed)
            {
                let reconciled = self.refresh_local_relay_publication().await;
                Self::absorb_background("relay configuration publication", reconciled)?;
            }
            return Err(error);
        }
        // Once a server is installed, later publication failures must not restart it again.
        self.maintenance.relay_configuration =
            Some(RelayCompletion::Pending(PrivateRelayApply::IfChanged));
        self.refresh_private_relay_access().await?;
        if let Err(error) = self.refresh_local_relay_publication().await {
            if error.is_deferred_publication() {
                Self::absorb_background("relay configuration publication", Err(error))?;
            } else {
                return Err(error);
            }
        }
        self.refresh_relay_candidates().await?;
        self.maintenance.relay_configuration = None;
        let _receiver_count = self
            .events
            .send(crate::state::RuntimeEvent::memberships_changed(
                self.state.revision,
            ));
        Ok(())
    }

    pub(crate) async fn refresh_private_relay_access(&self) -> Result<(), RuntimeError> {
        if let Some(server) = &self.private_relay_server {
            let authorizations = self
                .store
                .relay_authorizations(self.state.endpoint_id)
                .await?;
            server.replace_from_spaces(&authorizations);
        }
        Ok(())
    }
}

fn same_private_configuration(
    left: &ma2a_store::RelayConfiguration,
    right: &ma2a_store::RelayConfiguration,
) -> bool {
    left.private_provider_enabled == right.private_provider_enabled
        && left.listener_address == right.listener_address
        && left.private_relay_url == right.private_relay_url
        && left.served_spaces == right.served_spaces
        && left.transport == right.transport
}

async fn load_native_tls(
    provider: Option<&ma2a_net::PrivateRelayProviderConfig>,
) -> Result<Option<ma2a_net::LoadedRelayTls>, RuntimeError> {
    let Some(provider) = provider else {
        return Ok(None);
    };
    let ma2a_net::PrivateRelayTransport::NativeTls(tls) = provider.transport() else {
        return Ok(None);
    };
    let loaded = tls.load_tls_async().await.map_err(|error| {
        RuntimeError::new(RuntimeErrorKind::PrivateRelay(
            ma2a_net::PrivateRelayServerError::Tls(error),
        ))
    })?;
    Ok(Some(loaded))
}
