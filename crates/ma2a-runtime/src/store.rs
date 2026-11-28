mod backend_state;
mod command;
mod go_lease;
mod grant;
mod identity;
mod local_control;
mod membership;
mod mutation_replay;
mod pending_relay;
mod relay_state;
mod runner;
#[cfg(test)]
mod runner_tests;
mod services;

use ma2a_store::{KeyStore, Repository};
use tokio::sync::mpsc;

pub(crate) use crate::store_client::channel_error;

pub(crate) use command::StoreCommand;
pub(crate) use go_lease::GoDispatchLease;
pub(crate) use grant::{GrantRefusal, GrantResult, OwnedMemberGrant, SERVICE_CAPABILITIES};
pub(crate) use identity::Identity;
#[cfg(test)]
pub(crate) use local_control::RelayPublicationTestCommand;
pub(crate) use membership::{OwnedMemberRevocation, RemovedMember};
pub(crate) use mutation_replay::MutationReplayCommand;
pub(crate) use pending_relay::RelayExpiryPolicy;
pub(crate) use relay_state::with_parsed_relay_urls;
pub(crate) use services::{ProcessJob, ServiceGrant, ServiceStoreCommand, authorize};

/// Everything one enrollment commit needs from the caller.
pub(crate) struct EnrollmentPersistence {
    pub(crate) chain: ma2a_core::SpaceChain,
    pub(crate) owner_address: Box<ma2a_store::ValidatedAddressRecord>,
    pub(crate) local_endpoint_id: ma2a_core::EndpointId,
}

/// Durable outcome of one enrollment, including the membership the Store holds.
pub(crate) struct PersistedEnrollment {
    pub(crate) revision: u64,
    pub(crate) chain: ma2a_core::SpaceChain,
    pub(crate) memberships: std::collections::BTreeSet<ma2a_core::SpaceId>,
}

/// Outcome of one address publication sweep across every active Space.
pub(crate) struct AddressPublicationResult {
    pub(crate) revision: u64,
    pub(crate) advanced: bool,
    pub(crate) clock_behind: bool,
}

/// Effective signed window of a completed private-relay publication batch.
pub(crate) struct RelayPublicationResult {
    pub(crate) revision: u64,
    pub(crate) changed: bool,
    pub(crate) clock_behind: bool,
    pub(crate) issued_at_ms: u64,
    pub(crate) expires_at_ms: u64,
    pub(crate) published_spaces: Vec<ma2a_core::SpaceId>,
}

pub(crate) const STORE_CAPACITY: usize = 8;
#[derive(Clone, Debug)]
pub(crate) struct StoreClient {
    pub(crate) sender: mpsc::Sender<StoreCommand>,
}

pub(crate) struct StoreBackend {
    repository: Repository,
    key_store: KeyStore,
    lookup_version: u64,
    pending_relay_publication: Option<pending_relay::PendingRelayPublication>,
    #[cfg(test)]
    relay_publication_fail_after: Option<usize>,
    #[cfg(all(test, unix))]
    go_dispatch_hold: Option<std::time::Duration>,
}
