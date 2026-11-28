use std::sync::Arc;

use ma2a_net::{
    ControlCall, EchoCall, EchoMetrics, EnrollmentCall, RuntimeEndpoint, SpaceAddressLookup,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{Actor, COMMAND_CAPACITY, RuntimeHandle};
use crate::{RuntimeConnections, state::RuntimeStatus, store::StoreClient};

impl Actor {
    #[allow(
        clippy::too_many_arguments,
        reason = "the actor owns each independently constructed runtime subsystem"
    )]
    pub(crate) fn new(
        state: RuntimeStatus,
        endpoint: RuntimeEndpoint,
        store: StoreClient,
        enrollment_calls: mpsc::Receiver<EnrollmentCall>,
        control_calls: mpsc::Receiver<ControlCall>,
        echo_calls: mpsc::Receiver<EchoCall>,
        echo_metrics: EchoMetrics,
        lookup: SpaceAddressLookup,
        clock: Arc<dyn crate::RuntimeClock>,
        private_relay_server: Option<ma2a_net::PrivateRelayServer>,
    ) -> (Self, RuntimeHandle, CancellationToken) {
        let (command_sender, commands) = mpsc::channel(COMMAND_CAPACITY);
        let (events, _) = tokio::sync::broadcast::channel(COMMAND_CAPACITY);
        #[cfg(test)]
        let control_schedule_events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cancellation = CancellationToken::new();
        let echo_audit = crate::echo_audit::EchoAuditLog::default();
        let (relay_observation_sender, relay_observations) = mpsc::channel(COMMAND_CAPACITY);
        let relay_observer = endpoint.spawn_relay_observer(relay_observation_sender);
        let connections = RuntimeConnections::new(&endpoint.connection_manager());
        let maintenance = super::maintenance::Maintenance::default();
        let handle = RuntimeHandle::new(
            command_sender,
            store.clone(),
            events.clone(),
            echo_audit.clone(),
            echo_metrics.clone(),
            #[cfg(test)]
            Arc::clone(&control_schedule_events),
            #[cfg(test)]
            Arc::clone(&maintenance.faults),
            #[cfg(test)]
            Arc::clone(&maintenance.candidate_refresh_attempts),
            #[cfg(test)]
            Arc::clone(&maintenance.control_round_gate),
            #[cfg(all(test, any(target_os = "linux", windows)))]
            Arc::clone(&maintenance.proposed_ipv6_only_override),
            #[cfg(all(test, any(target_os = "linux", windows)))]
            Arc::clone(&maintenance.relay_ipv6_only_probes),
        );
        let control_sync_generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let actor = Self {
            state,
            endpoint,
            store,
            commands,
            events,
            clock,
            enrollment_calls,
            control_calls,
            control_tasks: tokio::task::JoinSet::new(),
            echo_calls,
            echo_tasks: tokio::task::JoinSet::new(),
            outbound_echoes: 0,
            departure_tasks: tokio::task::JoinSet::new(),
            departing: std::collections::BTreeSet::new(),
            redemption_tasks: tokio::task::JoinSet::new(),
            echo_audit,
            echo_metrics,
            connections,
            lookup,
            relay_observations,
            relay_observer,
            private_relay_server,
            maintenance,
            control_rounds: tokio::task::JoinSet::new(),
            control_queue: crate::control_actor::ControlRoundQueue::with_generation(Arc::clone(
                &control_sync_generation,
            )),
            synchronized_control_peers: crate::control_actor::SynchronizedControlPeers::new(
                control_sync_generation,
            ),
            control_round_history: std::collections::VecDeque::new(),
            view_sequence: 0,
            #[cfg(test)]
            control_schedule_events,
            cancellation: cancellation.child_token(),
        };
        (actor, handle, cancellation)
    }
}
