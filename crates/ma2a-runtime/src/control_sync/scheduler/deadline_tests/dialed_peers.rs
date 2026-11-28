use std::{future::pending, sync::Arc};

use ma2a_net::{
    CONTROL_DIAL_CONCURRENCY, CONTROL_ROUND_DEADLINE, EndpointBindOptions, RuntimeEndpoint,
    SpaceAddressLookup,
};
use ma2a_store::StoreConfig;
use tokio::sync::mpsc;

use super::{
    fixture::{FixedClock, TempState, TestResult},
    store_queue::seed_queued_peers,
};
use crate::{
    control_sync::{ControlRoundRequest, ControlRoundRunner, ControlRoundScope},
    store::{STORE_CAPACITY, StoreBackend, StoreClient},
};

#[tokio::test(start_paused = true)]
async fn undialed_prepared_peers_are_excluded_from_dialed_peers_at_deadline() -> TestResult {
    let dir = TempState::new("undialed-peers")?;
    let backend = StoreBackend::open(&StoreConfig::new(&dir.0))?;
    let (sender, receiver) = mpsc::channel(STORE_CAPACITY);
    let store_task = tokio::task::spawn_blocking(move || backend.run(receiver));
    let store = StoreClient::new(sender);
    let identity = store.initialize().await?;
    let local_id = identity.endpoint_id;
    let endpoint = RuntimeEndpoint::bind_with_lookup(
        identity.secret,
        SpaceAddressLookup::default(),
        EndpointBindOptions::new(mpsc::channel(1).0, None),
    )
    .await?;

    seed_queued_peers(&dir.0, local_id)?;
    let started_peers = Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let runner = ControlRoundRunner::new(
        store.clone(),
        endpoint.control_client(),
        Arc::new(FixedClock(10_000)),
    );
    let round_task = tokio::spawn(runner.run_with_dialer(
        ControlRoundRequest {
            local_endpoint_id: local_id,
            rotation: 0,
            now_ms: 10_000,
            scope: ControlRoundScope::all(),
        },
        {
            let started_peers = Arc::clone(&started_peers);
            move |peer, _| {
                started_peers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(peer);
                async move { pending::<Result<Vec<u8>, std::io::Error>>().await }
            }
        },
    ));

    while started_peers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len()
        < CONTROL_DIAL_CONCURRENCY
    {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(CONTROL_ROUND_DEADLINE).await;
    let outcome = round_task
        .await??
        .ok_or("expired round must return an incomplete outcome")?;
    let started = started_peers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(started.len(), CONTROL_DIAL_CONCURRENCY);
    assert_eq!(
        outcome.dialed_peers, started,
        "dialed_peers must record only peers whose dial started"
    );

    store.stop().await?;
    store_task.await?;
    drop(endpoint);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn unpolled_submitted_dial_is_excluded_from_dialed_peers_at_deadline() -> TestResult {
    let peer = ma2a_net::EndpointSecret::parse(&[0x45; 32])?.endpoint_id();
    let mut queue = super::super::DialQueue::new([crate::control_sync::PreparedControlPeer {
        peer,
        request: vec![1],
        spaces: Vec::new(),
    }]);
    let dialed_peers = Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let mut dials = tokio::task::JoinSet::new();
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let deadline = tokio::time::sleep(std::time::Duration::from_millis(1));
    tokio::pin!(deadline);
    tokio::time::advance(std::time::Duration::from_millis(1)).await;

    super::super::spawn_control_dials((&mut queue, &dialed_peers), &mut dials, {
        let started = Arc::clone(&started);
        move |_, _| {
            let started = Arc::clone(&started);
            async move {
                started.store(true, std::sync::atomic::Ordering::SeqCst);
                pending::<Result<Vec<u8>, std::io::Error>>().await
            }
        }
    });
    let result = super::super::run_before_deadline(&mut deadline, dials.join_next()).await;
    drop(dials);

    assert!(result.is_err());
    assert!(!started.load(std::sync::atomic::Ordering::SeqCst));
    let dialed_peers = dialed_peers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(
        dialed_peers.is_empty(),
        "peer submitted to JoinSet but dropped before first poll was recorded as dialed: {dialed_peers:?}"
    );
    Ok(())
}

struct ActiveDialGuard(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for ActiveDialGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn deadline_timeout_shuts_down_dials_before_returning_dialed_peers() -> TestResult {
    let dir = TempState::new("dial-shutdown")?;
    let backend = StoreBackend::open(&StoreConfig::new(&dir.0))?;
    let (sender, receiver) = mpsc::channel(STORE_CAPACITY);
    let store_task = tokio::task::spawn_blocking(move || backend.run(receiver));
    let store = StoreClient::new(sender);
    let identity = store.initialize().await?;
    let local_id = identity.endpoint_id;
    let endpoint = RuntimeEndpoint::bind_with_lookup(
        identity.secret,
        SpaceAddressLookup::default(),
        EndpointBindOptions::new(mpsc::channel(1).0, None),
    )
    .await?;

    seed_queued_peers(&dir.0, local_id)?;
    let active_dials = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered_tx = Arc::new(std::sync::Mutex::new(Some(entered_tx)));
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(0);
    let release_rx = Arc::new(std::sync::Mutex::new(Some(release_rx)));
    let runner = ControlRoundRunner::new(
        store.clone(),
        endpoint.control_client(),
        Arc::new(FixedClock(10_000)),
    );
    let mut round_task = tokio::spawn(runner.run_with_dialer_deadline(
        (
            ControlRoundRequest {
                local_endpoint_id: local_id,
                rotation: 0,
                now_ms: 10_000,
                scope: ControlRoundScope::all(),
            },
            std::time::Duration::from_millis(250),
        ),
        {
            let active_dials = Arc::clone(&active_dials);
            move |_, _| {
                let active_dials = Arc::clone(&active_dials);
                let entered_tx = Arc::clone(&entered_tx);
                let release_rx = Arc::clone(&release_rx);
                async move {
                    active_dials.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _guard = ActiveDialGuard(active_dials);
                    let gate = release_rx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    if let Some(rx) = gate {
                        let signal = entered_tx
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                        if let Some(tx) = signal {
                            let _ = tx.send(());
                        }
                        let _ = rx.recv();
                    }
                    pending::<Result<Vec<u8>, std::io::Error>>().await
                }
            }
        },
    ));

    tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx).await??;
    // Wait past the 250 ms deadline while one dial task is still mid-poll on another worker.
    let premature =
        tokio::time::timeout(std::time::Duration::from_millis(450), &mut round_task).await;
    drop(release_tx);

    let outcome = match premature {
        Ok(joined) => {
            let still_active = active_dials.load(std::sync::atomic::Ordering::SeqCst);
            let _ = joined;
            store.stop().await?;
            store_task.await?;
            drop(endpoint);
            return Err(format!(
                "round returned before active dial task shut down (still_active={still_active})"
            )
            .into());
        }
        Err(_) => tokio::time::timeout(std::time::Duration::from_secs(5), round_task)
            .await???
            .ok_or("expired round must return an incomplete outcome")?,
    };
    let still_active = active_dials.load(std::sync::atomic::Ordering::SeqCst);

    store.stop().await?;
    store_task.await?;
    drop(endpoint);

    assert!(!outcome.dialed_peers.is_empty());
    assert_eq!(
        still_active, 0,
        "dials must be shut down before taking dialed_peers snapshot (still_active={still_active})"
    );
    Ok(())
}
