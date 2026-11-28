use std::{
    error::Error,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use iroh::{EndpointAddr, SecretKey};
use ma2a_core::{
    ControlPageV1, ControlResponseV1, EndpointId, MemberCapabilities, SpaceId,
    SpaceManifestMembership, SpaceMemberV1, SpacePolicyV1, default_member_label,
};
use ma2a_net::{
    AddressLookupClock, EndpointBindOptions, EndpointSecret, RuntimeEndpoint, SpaceAddressLookup,
};
use ma2a_store::{OwnedSpaceUpdate, Repository, SpaceCreation, StoreConfig};
use tokio::sync::mpsc;

use crate::{
    RuntimeError,
    actor::{Actor, RuntimeHandle},
    state::{Connectivity, RuntimeStatus},
    store::{STORE_CAPACITY, StoreBackend, StoreClient},
};

pub(super) type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
static NEXT_STATE: AtomicU64 = AtomicU64::new(0);
pub(super) const NOW_MS: u64 = 10_000;

struct TempState(PathBuf);
impl TempState {
    fn new(label: &str) -> TestResult<Self> {
        let serial = NEXT_STATE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ma2a-inbound-proj-{label}-{}-{serial}",
            std::process::id()
        ));
        std::fs::create_dir(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        }
        #[cfg(windows)]
        ma2a_store::protect_private_directory(&path, "test inbound projection state directory")?;
        Ok(Self(path))
    }
}
impl Drop for TempState {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
struct FixedClock(i64);

impl crate::RuntimeClock for FixedClock {
    fn now_ms(&self) -> Result<i64, RuntimeError> {
        Ok(self.0)
    }
}

#[derive(Debug)]
struct FixedLookupClock(u64);

impl AddressLookupClock for FixedLookupClock {
    fn now_ms(&self) -> u64 {
        self.0
    }
}

pub(super) struct InboundFixture {
    _dir: TempState,
    pub(super) actor: Actor,
    pub(super) handle: RuntimeHandle,
    pub(super) store_task: tokio::task::JoinHandle<()>,
    pub(super) local_addr: EndpointAddr,
    pub(super) space_id: SpaceId,
    pub(super) sender_key: SecretKey,
    pub(super) target_key: SecretKey,
    pub(super) target_id: EndpointId,
    pub(super) target_endpoint: RuntimeEndpoint,
    pub(super) target_calls: Arc<AtomicUsize>,
    pub(super) target_task: tokio::task::JoinHandle<()>,
}

fn seed_three_peer_space(
    config: &StoreConfig,
    (local_id, sender_id, target_id): (EndpointId, EndpointId, EndpointId),
) -> TestResult<SpaceId> {
    let caps = MemberCapabilities::new(true, true);
    let local_member = SpaceMemberV1::new(local_id, default_member_label(local_id), caps)?;
    let sender_member = SpaceMemberV1::new(sender_id, "sender".to_owned(), caps)?;
    let target_member = SpaceMemberV1::new(target_id, "target".to_owned(), caps)?;
    let mut members = vec![local_member.clone(), sender_member, target_member];
    members.sort_by_key(SpaceMemberV1::endpoint_id);
    let mut repo = Repository::open(config)?;
    let space_id = repo
        .create_owned_space(&SpaceCreation::new(
            NOW_MS,
            local_member,
            SpacePolicyV1::phase_one_default(),
        ))?
        .space_id();
    repo.advance_owned_space(&OwnedSpaceUpdate::new(
        space_id,
        NOW_MS,
        SpaceManifestMembership::new(members, Vec::new()),
    ))?;
    Ok(space_id)
}

async fn bind_target_responder(
    target_seed: &[u8; 32],
    space_id: SpaceId,
) -> TestResult<(
    RuntimeEndpoint,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
)> {
    let (enroll_tx, _enroll_rx) = mpsc::channel(1);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
    let endpoint = RuntimeEndpoint::bind_with_lookup(
        EndpointSecret::parse(target_seed)?,
        SpaceAddressLookup::default(),
        EndpointBindOptions::new(enroll_tx, None).with_control(ctrl_tx, true),
    )
    .await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::clone(&calls);
    let task = tokio::spawn(async move {
        while let Some(call) = ctrl_rx.recv().await {
            if let Some(auth) = call.authorize()
                && let Ok((_, responder)) = auth.request().await
                && let Ok(page) = ControlPageV1::new(space_id, false, Vec::new())
                && let Ok(bytes) =
                    ControlResponseV1::new(vec![page]).and_then(|response| response.encode())
            {
                recorded.fetch_add(1, Ordering::SeqCst);
                responder.respond(Ok(bytes));
            }
        }
    });
    Ok((endpoint, calls, task))
}

pub(super) async fn setup_three_peer_fixture(label: &str, seed: u8) -> TestResult<InboundFixture> {
    let dir = TempState::new(label)?;
    let config = StoreConfig::new(&dir.0);
    let backend = StoreBackend::open(&config)?;
    let (sender, receiver) = mpsc::channel(STORE_CAPACITY);
    let store_task = tokio::task::spawn_blocking(move || backend.run(receiver));
    let store = StoreClient::new(sender);
    let identity = store.initialize().await?;
    let local_id = identity.endpoint_id;
    let sender_key = SecretKey::from_bytes(&[seed; 32]);
    let sender_id = EndpointId::from(sender_key.public());
    let target_seed = [seed.wrapping_add(1); 32];
    let target_key = SecretKey::from_bytes(&target_seed);
    let target_id = EndpointId::from(target_key.public());
    let space_id = seed_three_peer_space(&config, (local_id, sender_id, target_id))?;

    let lookup = SpaceAddressLookup::with_clock(Arc::new(FixedLookupClock(NOW_MS)));
    let map = store.load_relay_map(local_id, NOW_MS).await?;
    let (enroll_tx, enroll_rx) = mpsc::channel(1);
    let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
    let (echo_tx, echo_rx) = mpsc::channel(1);
    let endpoint = RuntimeEndpoint::bind_with_lookup(
        identity.secret,
        lookup.clone(),
        EndpointBindOptions::new(enroll_tx, None)
            .with_control(ctrl_tx, true)
            .with_echo(echo_tx)
            .with_relay_map(map.clone()),
    )
    .await?;
    let local_addr = endpoint.endpoint_addr();
    let metrics = endpoint.echo_metrics();
    let status = RuntimeStatus {
        endpoint_id: local_id,
        endpoint_addr: local_addr.clone(),
        endpoint_data: endpoint.endpoint_data()?,
        boot_id: [seed; 16],
        revision: store.revision().await?,
        memberships: [space_id].into(),
        ready: true,
        connectivity: Connectivity::DIRECT_ONLY,
        direct_reachable: false,
        relay: crate::reachability::RelayReachabilityState::new(map),
    };
    let (actor, handle, _) = Actor::new(
        status,
        endpoint,
        store,
        enroll_rx,
        ctrl_rx,
        echo_rx,
        metrics,
        lookup,
        Arc::new(FixedClock(i64::try_from(NOW_MS)?)),
        None,
    );
    actor.refresh_control_lookup().await?;
    let (target_endpoint, target_calls, target_task) =
        bind_target_responder(&target_seed, space_id).await?;

    Ok(InboundFixture {
        _dir: dir,
        actor,
        handle,
        store_task,
        local_addr,
        space_id,
        sender_key,
        target_key,
        target_id,
        target_endpoint,
        target_calls,
        target_task,
    })
}
