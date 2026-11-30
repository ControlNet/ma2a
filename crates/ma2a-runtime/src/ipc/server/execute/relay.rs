use std::net::SocketAddr;

use ma2a_core::ProtocolError;
use ma2a_store::{RelayConfiguration, RelayTransportConfiguration};

use crate::api::{ApiError, CommandResult, PrivateRelayView, PublicRelayView, RelayAddress};

use super::super::ConnectionContext;

pub(super) async fn private_configure(
    context: &ConnectionContext,
    command: &crate::api::Command,
) -> Result<CommandResult, ApiError> {
    let requested = command
        .private_relay_configuration()
        .ok_or_else(ApiError::invalid_input)?;
    let mut configuration = current(context).await?;
    configuration.private_provider_enabled = true;
    configuration.listener_address = Some(requested.listen.as_str().to_owned());
    configuration.private_relay_url = Some(requested.public_url.as_str().to_owned());
    configuration
        .served_spaces
        .clone_from(&requested.served_spaces);
    configuration.transport = Some(match requested.mode {
        crate::api::PrivateRelayMode::NativeTls => RelayTransportConfiguration::NativeTls {
            certificate_path: requested
                .certificate_path
                .as_ref()
                .ok_or_else(ApiError::invalid_input)?
                .as_str()
                .to_owned(),
            private_key_path: requested
                .private_key_path
                .as_ref()
                .ok_or_else(ApiError::invalid_input)?
                .as_str()
                .to_owned(),
        },
        crate::api::PrivateRelayMode::ExternalTermination => {
            if requested.certificate_path.is_some() || requested.private_key_path.is_some() {
                return Err(ApiError::invalid_input());
            }
            RelayTransportConfiguration::ExternalTlsTermination
        }
    });
    refuse_unusable(&configuration)?;
    let committed = context
        .handle
        .reconfigure_private_relay(configuration.clone())
        .await
        .map_err(|error| relay_error(&error, true))?;
    Ok(CommandResult::private_relay_configured(after_commit(
        private_view(committed.value()),
        &committed,
    )?)
    .at_revision(committed.revision()))
}

pub(super) async fn private_disable(
    context: &ConnectionContext,
) -> Result<CommandResult, ApiError> {
    let mut configuration = current(context).await?;
    configuration.private_provider_enabled = false;
    configuration.listener_address = None;
    configuration.private_relay_url = None;
    configuration.served_spaces.clear();
    configuration.transport = None;
    let committed = context
        .handle
        .set_relay_configuration_committed(configuration.clone())
        .await
        .map_err(|error| relay_error(&error, true))?;
    Ok(CommandResult::private_relay_status(after_commit(
        private_view(committed.value()),
        &committed,
    )?)
    .at_revision(committed.revision()))
}

pub(super) async fn private_status(
    context: &ConnectionContext,
) -> Result<CommandResult, ProtocolError> {
    let status = context
        .handle
        .relay_status()
        .await
        .map_err(|_| ProtocolError::INTERNAL)?;
    Ok(CommandResult::private_relay_status(private_view(&status)?).at_revision(status.revision))
}

pub(super) async fn public_configure(
    context: &ConnectionContext,
    url: &str,
) -> Result<CommandResult, ApiError> {
    refuse_unusable(&RelayConfiguration {
        public_fallback_enabled: true,
        public_relay_urls: vec![url.to_owned()],
        private_provider_enabled: false,
        listener_address: None,
        private_relay_url: None,
        served_spaces: Vec::new(),
        transport: None,
    })?;
    let mut configuration = current(context).await?;
    configuration.public_fallback_enabled = true;
    configuration.public_relay_urls = vec![url.to_owned()];
    let committed = context
        .handle
        .set_relay_configuration_committed(configuration)
        .await
        .map_err(|error| relay_error(&error, false))?;
    Ok(CommandResult::public_relay_configured(after_commit(
        public_view(committed.value()),
        &committed,
    )?)
    .at_revision(committed.revision()))
}

pub(super) async fn public_disable(context: &ConnectionContext) -> Result<CommandResult, ApiError> {
    let mut configuration = current(context).await?;
    configuration.public_fallback_enabled = false;
    configuration.public_relay_urls.clear();
    let committed = context
        .handle
        .set_relay_configuration_committed(configuration)
        .await
        .map_err(|error| relay_error(&error, false))?;
    Ok(CommandResult::public_relay_status(after_commit(
        public_view(committed.value()),
        &committed,
    )?)
    .at_revision(committed.revision()))
}

pub(super) async fn public_status(
    context: &ConnectionContext,
) -> Result<CommandResult, ProtocolError> {
    let status = context
        .handle
        .relay_status()
        .await
        .map_err(|_| ProtocolError::INTERNAL)?;
    Ok(CommandResult::public_relay_status(public_view(&status)?).at_revision(status.revision))
}

fn private_view(
    status: &crate::actor::RelayRuntimeStatus,
) -> Result<PrivateRelayView, ProtocolError> {
    let configuration: &RelayConfiguration = &status.configuration;
    let configured = configuration.private_provider_enabled;
    let applied_address = status
        .private_listen_addr
        .filter(|_| !status.convergence_pending);
    let address: SocketAddr = applied_address
        .map_or_else(
            || {
                configuration
                    .listener_address
                    .as_deref()
                    .unwrap_or("127.0.0.1:0")
                    .parse()
            },
            Ok,
        )
        .map_err(|_| ProtocolError::INTERNAL)?;
    let mode = match configuration.transport {
        Some(RelayTransportConfiguration::NativeTls { .. }) => "native_tls",
        Some(RelayTransportConfiguration::ExternalTlsTermination) | None => "external_termination",
    };
    Ok(PrivateRelayView::new(
        configured,
        RelayAddress::new(mode, &relay_host(address), address.port())
            .map_err(|_| ProtocolError::INTERNAL)?,
        status.applied_private.is_some() && !status.convergence_pending,
    ))
}

fn relay_host(address: SocketAddr) -> String {
    match address {
        SocketAddr::V4(v4) => v4.ip().to_string(),
        SocketAddr::V6(v6) if v6.scope_id() != 0 => format!("{}%{}", v6.ip(), v6.scope_id()),
        SocketAddr::V6(v6) => v6.ip().to_string(),
    }
}

/// Refuses, before anything runs, a configuration the Runtime could not apply, such as a
/// listener address that does not parse or an external TLS backend off loopback.
fn refuse_unusable(configuration: &RelayConfiguration) -> Result<(), ApiError> {
    ma2a_net::RuntimeRelayConfiguration::try_from(configuration.clone())
        .map(drop)
        .map_err(|_| ApiError::invalid_input())
}

/// The stored configuration a change starts from, read before anything runs.
async fn current(context: &ConnectionContext) -> Result<RelayConfiguration, ApiError> {
    context
        .handle
        .relay_configuration()
        .await
        .map_err(|_| ApiError::new(ProtocolError::INTERNAL))
}

/// A view that fails after its configuration committed still reports that commit.
fn after_commit<T, V>(
    view: Result<V, ProtocolError>,
    committed: &ma2a_store::Committed<T>,
) -> Result<V, ApiError> {
    view.map_err(|error| ApiError::from(error).after_commit(committed.revision()))
}

const fn relay_error(error: &crate::RuntimeError, outside_effect: bool) -> ApiError {
    let api = ApiError::new(ProtocolError::INTERNAL);
    match error.committed_revision() {
        Some(revision) => api.after_commit(revision),
        None if outside_effect && !error.is_pre_commit_relay() => api.indeterminate(),
        None if !outside_effect && error.is_channel() => api.indeterminate(),
        None => api,
    }
}

fn public_view(
    status: &crate::actor::RelayRuntimeStatus,
) -> Result<PublicRelayView, ProtocolError> {
    PublicRelayView::new(
        status.configuration.public_fallback_enabled,
        status.configuration.public_relay_urls.first().cloned(),
        status.public_relay_online,
    )
    .map_err(|_| ProtocolError::INTERNAL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::RelayRuntimeStatus;

    #[test]
    fn private_view_preserves_ipv6_scope_on_bound_and_configured_listeners() {
        let mut status = RelayRuntimeStatus {
            revision: 1,
            applied_private: None,
            convergence_pending: false,
            configuration: RelayConfiguration {
                public_fallback_enabled: false,
                public_relay_urls: Vec::new(),
                private_provider_enabled: true,
                listener_address: Some("[fe80::1234%3]:9443".to_owned()),
                private_relay_url: None,
                served_spaces: Vec::new(),
                transport: None,
            },
            private_listen_addr: Some("[fe80::1234%2]:8443".parse().expect("scoped addr")),
            public_relay_online: false,
        };
        let bound = private_view(&status).expect("bound view");
        assert_eq!((bound.host.as_str(), bound.port), ("fe80::1234%2", 8443));

        status.convergence_pending = true;
        let pending = private_view(&status).expect("pending view");
        assert_eq!(
            (pending.host.as_str(), pending.port),
            ("fe80::1234%3", 9443)
        );

        status.convergence_pending = false;
        status.private_listen_addr = Some("[::1]:8443".parse().expect("v6 loopback"));
        assert_eq!(private_view(&status).expect("v6 view").host, "::1");
        status.private_listen_addr = Some("127.0.0.1:8443".parse().expect("v4 loopback"));
        assert_eq!(private_view(&status).expect("v4 view").host, "127.0.0.1");
    }
}
