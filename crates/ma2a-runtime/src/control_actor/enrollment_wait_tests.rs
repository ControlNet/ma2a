use std::{sync::Arc, time::Duration};

use ma2a_core::{
    AddressRecordScope, AddressRecordValidity, EndpointId, MemberCapabilities,
    SpaceAddressRecordV1, SpaceAuthoritySecret, SpaceChain, SpaceGenesisOwner, SpaceGenesisV1,
    SpaceId, SpaceManifestLink, SpaceManifestMembership, SpaceManifestV1, SpaceMemberV1,
    SpacePolicyV1,
};
use ma2a_net::{AddressLookupClock, EndpointBindOptions, RuntimeEndpoint, SpaceAddressLookup};
use ma2a_store::{
    AddressRecordTarget, AddressRecordValidation, StoreConfig, ValidatedAddressRecord,
};
use tokio::sync::mpsc;

use crate::{
    RuntimeError,
    actor::{Actor, RuntimeHandle},
    state::{Connectivity, RuntimeStatus},
    store::{STORE_CAPACITY, StoreBackend, StoreClient},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const NOW_MS: u64 = 10_000;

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

struct TempState(std::path::PathBuf);

impl TempState {
    fn new(label: &str) -> TestResult<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce)?;
        let path = std::env::temp_dir().join(format!(
            "ma2a-enroll-wait-{label}-{:016x}",
            u64::from_le_bytes(nonce)
        ));
        std::fs::create_dir(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        }
        #[cfg(windows)]
        ma2a_store::protect_private_directory(&path, "test enroll wait state directory")?;
        Ok(Self(path))
    }
}

impl Drop for TempState {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

async fn setup_actor(
    dir: &TempState,
) -> TestResult<(Actor, RuntimeHandle, tokio::task::JoinHandle<()>)> {
    let backend = StoreBackend::open(&StoreConfig::new(&dir.0))?;
    let (sender, receiver) = mpsc::channel(STORE_CAPACITY);
    let store_task = tokio::task::spawn_blocking(move || backend.run(receiver));
    let store = StoreClient::new(sender);
    let identity = store.initialize().await?;
    let local_id = identity.endpoint_id;
    let lookup = SpaceAddressLookup::with_clock(Arc::new(FixedLookupClock(NOW_MS)));
    let map = store.load_relay_map(local_id, NOW_MS).await?;
    let (enroll_tx, enroll_rx) = mpsc::channel(1);
    let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
    let (echo_tx, echo_rx) = mpsc::channel(1);
    let endpoint = RuntimeEndpoint::bind_with_lookup(
        identity.secret,
        lookup.clone(),
        EndpointBindOptions::new(enroll_tx, None)
            .with_control(ctrl_tx, false)
            .with_echo(echo_tx)
            .with_relay_map(map.clone()),
    )
    .await?;
    let status = RuntimeStatus {
        endpoint_id: local_id,
        endpoint_addr: endpoint.endpoint_addr(),
        endpoint_data: endpoint.endpoint_data()?,
        boot_id: [0x56; 16],
        revision: store.revision().await?,
        memberships: std::collections::BTreeSet::new(),
        ready: true,
        connectivity: Connectivity::DIRECT_ONLY,
        direct_reachable: false,
        relay: crate::reachability::RelayReachabilityState::new(map),
    };
    let metrics = endpoint.echo_metrics();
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
    Ok((actor, handle, store_task))
}

async fn persist_remote_enrollment(
    (store, local_id): (&StoreClient, EndpointId),
    (owner_key, owner_endpoint): (&iroh::SecretKey, &RuntimeEndpoint),
) -> TestResult<SpaceId> {
    let owner_id = EndpointId::from(owner_key.public());
    let auth = SpaceAuthoritySecret::from_bytes([0x57; 32]);
    let owner_member = SpaceMemberV1::new(
        owner_id,
        "owner".to_owned(),
        MemberCapabilities::new(true, true),
    )?;
    let local_member = SpaceMemberV1::new(
        local_id,
        "cand".to_owned(),
        MemberCapabilities::new(true, true),
    )?;
    let genesis = SpaceGenesisV1::create(
        NOW_MS,
        auth.public_key(),
        SpaceGenesisOwner::new(owner_member.clone(), SpacePolicyV1::phase_one_default()),
    )?
    .sign(&auth)?;
    let gen0 = SpaceChain::from_genesis(genesis)?;
    let mut members = vec![owner_member, local_member];
    members.sort_by_key(SpaceMemberV1::endpoint_id);
    let manifest1 = SpaceManifestV1::new(
        SpaceManifestLink::new(gen0.space_id(), 1, gen0.latest_hash()),
        NOW_MS + 1,
        SpaceManifestMembership::new(members, Vec::new()),
    )?
    .sign(&auth)?;
    let mut chain = gen0;
    chain.apply(&manifest1)?;
    let auth_view = ma2a_core::SpaceAuthorizationView::from_chain(&chain);
    let owner_record = SpaceAddressRecordV1::new(
        AddressRecordScope::new(chain.space_id(), owner_id),
        AddressRecordValidity::new(1, NOW_MS, NOW_MS + 600_000)?,
        owner_endpoint.endpoint_data()?,
    )
    .sign(owner_key)?;
    let validated_addr = ValidatedAddressRecord::parse(
        owner_record.canonical_bytes(),
        AddressRecordValidation::new(
            AddressRecordTarget::new(chain.space_id(), owner_id),
            &auth_view,
            NOW_MS,
        ),
    )?;
    store
        .persist_enrollment(crate::store::EnrollmentPersistence {
            chain: chain.clone(),
            owner_address: Box::new(validated_addr),
            local_endpoint_id: local_id,
        })
        .await?;
    Ok(chain.space_id())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round_prepared_after_persist_enrollment_waits_for_lookup_version() -> TestResult {
    let dir = TempState::new("enroll-wait")?;
    let (actor, handle, store_task) = setup_actor(&dir).await?;
    let local_id = actor.state.endpoint_id;

    let (owner_enroll_tx, _owner_enroll_rx) = mpsc::channel(1);
    let (owner_ctrl_tx, mut owner_ctrl_rx) = mpsc::channel(4);
    let owner_key = iroh::SecretKey::from_bytes(&[0x55; 32]);
    let owner_id = EndpointId::from(owner_key.public());
    let owner_endpoint = RuntimeEndpoint::bind_with_lookup(
        ma2a_net::EndpointSecret::parse(&[0x55; 32])?,
        SpaceAddressLookup::default(),
        EndpointBindOptions::new(owner_enroll_tx, None).with_control(owner_ctrl_tx, true),
    )
    .await?;

    let space_id =
        persist_remote_enrollment((&actor.store, local_id), (&owner_key, &owner_endpoint)).await?;
    let owner_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let recorded = Arc::clone(&owner_calls);
    let owner_task = tokio::spawn(async move {
        while let Some(call) = owner_ctrl_rx.recv().await {
            if let Some(auth) = call.authorize()
                && let Ok((_, responder)) = auth.request().await
                && let Ok(page) = ma2a_core::ControlPageV1::new(space_id, false, Vec::new())
                && let Ok(bytes) =
                    ma2a_core::ControlResponseV1::new(vec![page]).and_then(|r| r.encode())
            {
                recorded.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                responder.respond(Ok(bytes));
            }
        }
    });

    let actor_task = tokio::spawn(async move {
        let mut actor = actor;
        let scheduled = actor
            .control_queue
            .request(crate::control_sync::ControlRoundScope::peer(owner_id), None)
            .ok_or("missing scheduled round")?;
        let mut runner_handle = tokio::spawn({
            let store = actor.store.clone();
            let client = actor.endpoint.control_client();
            let clock = Arc::clone(&actor.clock);
            let lookup_version = actor.maintenance.lookup_version.subscribe();
            async move {
                crate::control_sync::ControlRoundRunner::new(store, client, clock)
                    .with_lookup_version(lookup_version)
                    .run(crate::control_sync::ControlRoundRequest {
                        local_endpoint_id: local_id,
                        rotation: scheduled.rotation(),
                        now_ms: NOW_MS,
                        scope: scheduled.scope().clone(),
                    })
                    .await
            }
        });
        let premature = tokio::time::timeout(Duration::from_millis(300), &mut runner_handle).await;
        assert!(
            premature.is_err(),
            "round prepared after persist_enrollment did not wait for lookup_version: {premature:?}"
        );
        actor.refresh_control_lookup().await?;
        let outcome = tokio::time::timeout(Duration::from_secs(5), runner_handle).await???;
        assert!(outcome.is_some());
        actor.finish(false).await?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    });

    actor_task.await??;
    assert!(owner_calls.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    drop(handle);
    owner_task.abort();
    owner_endpoint.shutdown().await?;
    store_task.await?;
    Ok(())
}
