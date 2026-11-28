use std::{
    collections::BTreeSet,
    error::Error,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use iroh::SecretKey;
use ma2a_core::{AddressEndpointDataV1, EndpointId};
use ma2a_net::{AddressLookupClock, EndpointBindOptions, RuntimeEndpoint, SpaceAddressLookup};
use ma2a_store::{Repository, StoreConfig, StoreError};
use tokio::sync::mpsc;

use super::round_tests::{member, share_space_with};
use crate::{
    RuntimeError,
    actor::{Actor, RuntimeHandle, maintenance::FaultPoint},
    control_sync::ControlChanges,
    state::{Connectivity, RuntimeStatus},
    store::{STORE_CAPACITY, StoreBackend, StoreClient},
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
static NEXT_STATE: AtomicU64 = AtomicU64::new(0);

struct TempState(PathBuf);

impl TempState {
    fn new(label: &str) -> TestResult<Self> {
        let serial = NEXT_STATE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ma2a-lookup-tests-{label}-{}-{serial}",
            std::process::id()
        ));
        std::fs::create_dir(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        }
        #[cfg(windows)]
        ma2a_store::protect_private_directory(&path, "test lookup state directory")?;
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
    fn now_ms(&self) -> Result<i64, crate::RuntimeError> {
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

async fn actor_with_saved_route(
    config: &StoreConfig,
    peer: &SecretKey,
) -> TestResult<(
    Actor,
    RuntimeHandle,
    SpaceAddressLookup,
    tokio::task::JoinHandle<()>,
)> {
    let backend = StoreBackend::open(config)?;
    let (sender, receiver) = mpsc::channel(STORE_CAPACITY);
    let store_task = tokio::task::spawn_blocking(move || backend.run(receiver));
    let store = StoreClient::new(sender);
    let identity = store.initialize().await?;
    let local_id = identity.endpoint_id;
    {
        let mut repository = Repository::open(config)?;
        share_space_with(
            &mut repository,
            (&member(local_id, "local")?, peer),
            AddressEndpointDataV1::new(vec![iroh_base::TransportAddr::Ip(
                "127.0.0.1:41234".parse()?,
            )])?,
        )?;
    }
    let lookup = SpaceAddressLookup::with_clock(Arc::new(FixedLookupClock(50)));
    let (enroll_tx, enroll_rx) = mpsc::channel(1);
    let (ctrl_tx, ctrl_rx) = mpsc::channel(1);
    let (echo_tx, echo_rx) = mpsc::channel(1);
    let map = store.load_relay_map(local_id, 50).await?;
    let endpoint = RuntimeEndpoint::bind_with_lookup(
        identity.secret,
        lookup.clone(),
        EndpointBindOptions::new(enroll_tx, None)
            .with_control(ctrl_tx, false)
            .with_echo(echo_tx)
            .with_relay_map(map.clone()),
    )
    .await?;
    let metrics = endpoint.echo_metrics();
    let status = RuntimeStatus {
        endpoint_id: local_id,
        endpoint_addr: endpoint.endpoint_addr(),
        endpoint_data: endpoint.endpoint_data()?,
        boot_id: [0x65; 16],
        revision: store.revision().await?,
        memberships: BTreeSet::new(),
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
        lookup.clone(),
        Arc::new(FixedClock(50)),
        None,
    );
    Ok((actor, handle, lookup, store_task))
}

#[test]
fn load_lookup_reads_saved_route_while_independent_writer_holds_write_lock() -> TestResult {
    let state = TempState::new("wal-write-lock")?;
    let config = StoreConfig::new(&state.0);
    let mut repository = Repository::open(&config)?;
    let local_id = EndpointId::from(SecretKey::from_bytes(&[0x31; 32]).public());
    let peer = SecretKey::from_bytes(&[0x32; 32]);
    let peer_id = EndpointId::from(peer.public());
    share_space_with(
        &mut repository,
        (&member(local_id, "local")?, &peer),
        AddressEndpointDataV1::new(Vec::new())?,
    )?;

    let writer = rusqlite::Connection::open(config.database_path())?;
    writer.execute_batch("BEGIN IMMEDIATE;")?;

    let loaded = super::load_lookup(&repository, local_id, 50);
    let _ = writer.execute_batch("ROLLBACK;");

    let lookup = loaded?;
    assert_eq!(lookup.addresses.len(), 1);
    let loaded_peer = lookup
        .addresses
        .first()
        .ok_or("missing validated address")?
        .record()
        .record()
        .endpoint_id();
    assert_eq!(loaded_peer, peer_id);
    Ok(())
}

#[test]
fn load_lookup_rejects_tampered_persisted_metadata() -> TestResult {
    let state = TempState::new("metadata-mismatch")?;
    let config = StoreConfig::new(&state.0);
    let mut repository = Repository::open(&config)?;
    let local_id = EndpointId::from(SecretKey::from_bytes(&[0x33; 32]).public());
    let peer = SecretKey::from_bytes(&[0x34; 32]);
    share_space_with(
        &mut repository,
        (&member(local_id, "local")?, &peer),
        AddressEndpointDataV1::new(Vec::new())?,
    )?;
    drop(repository);

    rusqlite::Connection::open(config.database_path())?
        .execute("UPDATE address_state SET sequence = 0", [])?;
    let repository = Repository::open(&config)?;
    assert!(super::load_lookup(&repository, local_id, 50).is_err());
    drop(repository);

    rusqlite::Connection::open(config.database_path())?.execute(
        "UPDATE address_state SET sequence = 1, record_hash = ?1",
        [[0xAA_u8; 32].as_slice()],
    )?;
    let repository = Repository::open(&config)?;
    assert!(super::load_lookup(&repository, local_id, 50).is_err());
    Ok(())
}

#[tokio::test]
async fn lookup_refresh_under_write_lock_and_transient_store_error_keeps_actor_running()
-> TestResult {
    let state = TempState::new("actor-write-lock")?;
    let config = StoreConfig::new(&state.0);
    let peer = SecretKey::from_bytes(&[0x36; 32]);
    let (mut actor, handle, lookup, store_task) = actor_with_saved_route(&config, &peer).await?;
    actor.maintenance.fail_once(
        FaultPoint::ControlLookupLoad,
        RuntimeError::from(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ))),
    );
    actor.retain_control_completion(
        ControlChanges {
            manifest: false,
            address: true,
            relay: false,
        },
        BTreeSet::new(),
    );
    actor.schedule_control_projection();

    let writer = rusqlite::Connection::open(config.database_path())?;
    writer.execute_batch("BEGIN IMMEDIATE;")?;

    let actor_task = tokio::spawn(actor.run());
    let installed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if lookup.resolve_endpoint(peer.public()).is_some() || actor_task.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;

    let _ = writer.execute_batch("ROLLBACK;");
    assert!(
        !actor_task.is_finished(),
        "Actor shut down on lookup refresh"
    );
    assert!(installed.is_ok(), "lookup did not install under WAL");
    assert!(lookup.resolve_endpoint(peer.public()).is_some());

    handle.shutdown().await?;
    actor_task.await??;
    store_task.await?;
    Ok(())
}
