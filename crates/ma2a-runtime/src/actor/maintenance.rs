use ma2a_net::IrohRelayObservation;

#[derive(Default)]
pub(crate) struct Maintenance {
    pub(crate) fatal: Option<crate::RuntimeError>,
    pub(crate) control_completion: Option<crate::control_actor::completion::PendingControl>,
    pub(crate) control_projections: tokio::task::JoinSet<()>,
    pub(crate) control_projection_failures: u32,
    pub(crate) lookup_version: tokio::sync::watch::Sender<u64>,
    pub(crate) relay_configuration: Option<super::relay_server::RelayCompletion>,
    pub(crate) relay_configuration_generation: u64,
    pub(crate) relay_tls_loading: Option<u64>,
    pub(crate) relay_tls_loads: tokio::task::JoinSet<(
        u64,
        ma2a_net::NativeRelayTlsConfig,
        Result<ma2a_net::LoadedRelayTls, ma2a_net::RelayTlsError>,
    )>,
    pub(crate) membership_pending: Option<crate::control_sync::ControlRoundTrigger>,
    pub(crate) enrollment: Option<crate::enrollment::completion::PendingEnrollment>,
    pub(crate) pending_observation: Option<IrohRelayObservation>,
    pub(crate) address_lookup_pending: bool,
    pub(crate) relay_followup_pending: bool,
    pub(crate) published_relay: std::collections::BTreeMap<ma2a_core::SpaceId, PublishedRelaySpace>,
    #[cfg(test)]
    pub(crate) faults:
        std::sync::Arc<std::sync::Mutex<Vec<(FaultPoint, crate::error::RuntimeError)>>>,
    #[cfg(test)]
    pub(crate) candidate_refresh_attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    pub(crate) relay_map_apply_attempts: usize,
    #[cfg(test)]
    pub(crate) control_round_gate: std::sync::Arc<std::sync::Mutex<Option<ControlRoundGate>>>,
    #[cfg(all(test, any(target_os = "linux", windows)))]
    pub(crate) proposed_ipv6_only_override: std::sync::Arc<std::sync::Mutex<Option<bool>>>,
    #[cfg(all(test, any(target_os = "linux", windows)))]
    pub(crate) relay_ipv6_only_probes: std::sync::Arc<std::sync::Mutex<Option<RelayIpv6Probes>>>,
}

#[cfg(all(test, any(target_os = "linux", windows)))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct RelayIpv6Probes {
    pub(crate) before: Option<bool>,
    pub(crate) after: Option<bool>,
}

#[cfg(test)]
#[derive(Debug)]
pub(crate) struct ControlRoundGate {
    pub(crate) entered: tokio::sync::oneshot::Sender<()>,
    pub(crate) release: tokio::sync::oneshot::Receiver<()>,
}

pub(crate) struct PublishedRelaySpace {
    pub(crate) relay_url: String,
    pub(crate) issued_at_ms: u64,
    pub(crate) expires_at_ms: u64,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FaultPoint {
    PrivateRelayStart,
    PrivateRelayShutdown,
    EnrollmentCompletion,
    ControlLookupLoad,
    RelayCandidateLoad,
    RelayMapApply,
    RelayObservationPersist,
    EndpointObservationPersist,
    AddressObservation,
    AddressPublication,
    RelayPublication,
}

#[cfg(test)]
impl Maintenance {
    pub(crate) fn fail_once(&self, point: FaultPoint, error: crate::error::RuntimeError) {
        self.faults
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((point, error));
    }

    pub(crate) fn check(&self, point: FaultPoint) -> Result<(), crate::error::RuntimeError> {
        let failure = {
            let mut faults = self
                .faults
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            faults
                .iter()
                .position(|(at, _)| *at == point)
                .map(|index| faults.remove(index).1)
        };
        failure.map_or(Ok(()), Err)
    }
}
