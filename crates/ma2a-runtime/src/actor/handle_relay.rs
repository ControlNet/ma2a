use tokio::sync::oneshot;

use crate::error::{RuntimeError, RuntimeErrorKind};

use super::{Command, RelayConfigurationPart, RuntimeHandle};

#[derive(Clone, Debug)]
pub(crate) struct RelayRuntimeStatus {
    pub(crate) revision: u64,
    pub(crate) applied_private: Option<ma2a_net::PrivateRelayProviderConfig>,
    pub(crate) convergence_pending: bool,
    pub(crate) configuration: ma2a_store::RelayConfiguration,
    pub(crate) private_listen_addr: Option<std::net::SocketAddr>,
    pub(crate) public_relay_online: bool,
}

impl RuntimeHandle {
    pub(crate) async fn relay_status(&self) -> Result<RelayRuntimeStatus, RuntimeError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(Command::RelayStatus { reply })
            .await
            .map_err(|_| RuntimeError::new(RuntimeErrorKind::Channel))?;
        response
            .await
            .map_err(|_| RuntimeError::new(RuntimeErrorKind::Channel))?
    }

    #[cfg(test)]
    pub(crate) async fn set_relay_configuration(
        &self,
        configuration: ma2a_store::RelayConfiguration,
    ) -> Result<u64, RuntimeError> {
        assert!(
            !configuration.public_fallback_enabled && configuration.public_relay_urls.is_empty(),
            "actor tests configure only the private relay half via set_relay_configuration"
        );
        Ok(self
            .apply_relay_configuration(
                private_part(configuration),
                super::relay_server::PrivateRelayApply::IfChanged,
            )
            .await?
            .revision())
    }

    #[cfg(test)]
    pub(crate) async fn reconfigure_private_relay(
        &self,
        configuration: ma2a_store::RelayConfiguration,
    ) -> Result<ma2a_store::Committed<RelayRuntimeStatus>, RuntimeError> {
        assert!(
            !configuration.public_fallback_enabled && configuration.public_relay_urls.is_empty(),
            "actor tests configure only the private relay half via reconfigure_private_relay"
        );
        self.apply_relay_configuration(
            private_part(configuration),
            super::relay_server::PrivateRelayApply::Reload,
        )
        .await
    }

    pub(crate) async fn apply_relay_configuration(
        &self,
        part: RelayConfigurationPart,
        mode: super::relay_server::PrivateRelayApply,
    ) -> Result<ma2a_store::Committed<RelayRuntimeStatus>, RuntimeError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(Command::SetRelayConfiguration { part, mode, reply })
            .await
            .map_err(|_| RuntimeError::new(RuntimeErrorKind::Channel))?;
        response
            .await
            .map_err(|_| RuntimeError::new(RuntimeErrorKind::Channel))?
    }
}

#[cfg(test)]
fn private_part(configuration: ma2a_store::RelayConfiguration) -> RelayConfigurationPart {
    RelayConfigurationPart::Private {
        enabled: configuration.private_provider_enabled,
        listener_address: configuration.listener_address,
        private_relay_url: configuration.private_relay_url,
        served_spaces: configuration.served_spaces,
        transport: configuration.transport,
    }
}
