//! Concurrent identical-`RequestId` submissions execute at most once.
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use iroh::{
    Endpoint, RelayMode,
    endpoint::{Connection, presets},
    protocol::{AcceptError, ProtocolHandler, Router},
};
use ma2a_core::{
    EndpointId, EnrollmentPage, SpaceAuthorizationView, SpaceId, SpaceManifestMembership,
    SpaceRevocationV1,
};
use ma2a_net::{AddressPublishRequest, AddressPublisher, ENROLLMENT_ALPN};
use ma2a_store::{KeyKind, KeyReference, KeyStore, OwnedSpaceUpdate, Repository};
use serde_json::Value;
use tokio::{
    sync::{Barrier, oneshot},
    time::timeout,
};

use super::{
    space_leave_outcomes::{PROMPT, enroll_pair, leave_command, serve_member},
    *,
};

type Gate = (oneshot::Sender<()>, oneshot::Receiver<()>);

#[derive(Clone, Debug)]
struct GatedDeparturePeer {
    calls: Arc<AtomicUsize>,
    pages: Arc<Vec<Vec<u8>>>,
    gate: Arc<Mutex<Option<Gate>>>,
}

impl ProtocolHandler for GatedDeparturePeer {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let (mut send, mut receive) = connection.accept_bi().await?;
        let _request = receive.read_to_end(4_096).await.map_err(io::Error::other)?;
        self.calls.fetch_add(1, Ordering::SeqCst);
        let gate = self.gate.lock().ok().and_then(|mut slot| slot.take());
        if let Some((arrived, resume)) = gate {
            let _sent = arrived.send(());
            let _resumed = resume.await;
        }
        let count = u16::try_from(self.pages.len())
            .map_err(io::Error::other)?
            .to_be_bytes();
        send.write_all(&[0, count[0], count[1]])
            .await
            .map_err(io::Error::other)?;
        for page in self.pages.iter() {
            let len = u32::try_from(page.len())
                .map_err(io::Error::other)?
                .to_be_bytes();
            send.write_all(&len).await.map_err(io::Error::other)?;
            send.write_all(page).await.map_err(io::Error::other)?;
        }
        send.finish().map_err(io::Error::other)?;
        connection.closed().await;
        Ok(())
    }
}

fn now_ms() -> TestResult<u64> {
    let elapsed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    Ok(u64::try_from(elapsed.as_millis())?)
}

fn sign_member_removal_pages(
    owner_config: &StoreConfig,
    space: SpaceId,
    member_id: EndpointId,
) -> TestResult<Vec<Vec<u8>>> {
    let mut repo = Repository::open(owner_config)?;
    let chain = repo.load_space_chain(space)?.ok_or("owner chain missing")?;
    let members = chain
        .members()
        .iter()
        .filter(|entry| entry.endpoint_id() != member_id)
        .cloned()
        .collect();
    let mut revocations = chain.revocations().to_vec();
    revocations.push(SpaceRevocationV1::new(member_id));
    revocations.sort_by_key(|revocation| revocation.endpoint_id());
    let update = OwnedSpaceUpdate::new(
        space,
        now_ms()?,
        SpaceManifestMembership::new(members, revocations),
    );
    let advanced = repo.advance_owned_space(&update)?.chain().clone();
    EnrollmentPage::paginate(&advanced)?
        .iter()
        .map(EnrollmentPage::encode)
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

fn is_pending_answer(value: &Value) -> bool {
    value.get("error").and_then(Value::as_str) == Some(ProtocolError::UNAVAILABLE.name())
        && value.get("remediation") == Some(&Value::Null)
}

fn spawn_call(
    paths: IpcPaths,
    cmd: api::Command,
    barrier: Arc<Barrier>,
) -> tokio::task::JoinHandle<Result<Vec<u8>, IpcError>> {
    tokio::spawn(async move {
        barrier.wait().await;
        LocalApiClient::new(paths).call(&cmd).await
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_store_only_mutation_executes_once() -> TestResult {
    let state = TempState::new_named("concurrent-store-only")?;
    let runtime = Runtime::start(StoreConfig::new(&state.0)).await?;
    let control = CurrentUserRuntime::open_at(
        &state.0,
        Arc::new(SystemClock::default()),
        WebAuthConfig::default(),
    )
    .await?;
    let paths = IpcPaths::new(&state.0)?;
    let server = LiveServer::spawn(
        LocalApiServer::bind_for_launch(paths.clone(), runtime.handle(), control, None).await?,
    );

    for round in 0_u8..4 {
        let req_id = format!("{:02x}", 0xd0 + round).repeat(16);
        let command = api::decode_command(&serde_json::to_vec(&serde_json::json!({
            "version": 1, "operation": "space_create",
            "request_id": req_id, "name": format!("concurrent-{round}"),
        }))?)?;
        let barrier = Arc::new(Barrier::new(2));
        let first = spawn_call(paths.clone(), command.clone(), Arc::clone(&barrier));
        let second = spawn_call(paths.clone(), command.clone(), barrier);
        let reply_a: Value = serde_json::from_slice(&timeout(PROMPT, first).await???)?;
        let reply_b: Value = serde_json::from_slice(&timeout(PROMPT, second).await???)?;

        let a_ok = reply_a.pointer("/result/type").and_then(Value::as_str) == Some("space_created");
        let b_ok = reply_b.pointer("/result/type").and_then(Value::as_str) == Some("space_created");
        assert!(
            a_ok || b_ok,
            "expected one success: a={reply_a}, b={reply_b}"
        );
        let (winner, other) = if a_ok {
            (&reply_a, &reply_b)
        } else {
            (&reply_b, &reply_a)
        };
        assert!(
            other == winner || is_pending_answer(other),
            "second call must replay or return pending: winner={winner}, other={other}"
        );
        let replayed: Value = serde_json::from_slice(
            &timeout(PROMPT, LocalApiClient::new(paths.clone()).call(&command)).await??,
        )?;
        assert_eq!(&replayed, winner);
        assert_eq!(
            runtime.handle().snapshot().await?.spaces().len(),
            usize::from(round) + 1
        );
    }

    assert_eq!(server.cancel().await?, ServerExit::Cancelled);
    paths.remove_stale_endpoint()?;
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_allowlisted_space_leave_executes_once_with_stub_peer() -> TestResult {
    let owner_state = TempState::new_named("concurrent-leave-owner")?;
    let member_state = TempState::new_named("concurrent-leave-member")?;
    let (owner, member, space) = enroll_pair(&owner_state, &member_state, 0xd8).await?;
    let member_id = member.handle().status().await?.endpoint_id();
    timeout(PROMPT, owner.shutdown()).await??;
    let pages = sign_member_removal_pages(&StoreConfig::new(&owner_state.0), space, member_id)?;

    let protected = KeyStore::open(&owner_state.0)?.read(
        KeyKind::Endpoint,
        &KeyReference::parse("endpoint-identity-v1")?,
    )?;
    let owner_secret = iroh::SecretKey::from_bytes(&<[u8; 32]>::try_from(protected.as_ref())?);
    let calls = Arc::new(AtomicUsize::new(0));
    let (arrived_tx, arrived_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();
    let mock = Endpoint::builder(presets::Minimal)
        .secret_key(owner_secret.clone())
        .relay_mode(RelayMode::Disabled)
        .clear_address_lookup()
        .alpns(vec![ENROLLMENT_ALPN.to_vec()])
        .bind()
        .await?;
    let mock_addr = mock.addr();
    let peer = GatedDeparturePeer {
        calls: Arc::clone(&calls),
        pages: Arc::new(pages),
        gate: Arc::new(Mutex::new(Some((arrived_tx, resume_rx)))),
    };
    let router = Router::builder(mock).accept(ENROLLMENT_ALPN, peer).spawn();

    let member_config = StoreConfig::new(&member_state.0);
    {
        let mut repo = Repository::open(&member_config)?;
        let chain = repo
            .load_space_chain(space)?
            .ok_or("member chain missing")?;
        let auth = SpaceAuthorizationView::from_chain(&chain);
        AddressPublisher::new(owner_secret, mock_addr)?.publish(
            &mut repo,
            AddressPublishRequest::new(&auth, now_ms()?).force_advance(),
        )?;
    }
    timeout(PROMPT, member.shutdown()).await??;
    let member = Runtime::start(member_config).await?;
    let (server, client) = serve_member(&member_state, &member).await?;
    let paths = IpcPaths::new(&member_state.0)?;
    let command = leave_command(space, &"d9".repeat(16))?;

    let barrier = Arc::new(Barrier::new(2));
    let mut task_a = spawn_call(paths.clone(), command.clone(), Arc::clone(&barrier));
    let mut task_b = spawn_call(paths, command.clone(), barrier);

    // One connection wins admission and reaches the stub peer; the other must answer pending.
    timeout(PROMPT, arrived_rx).await??;
    let (pending_bytes, winner_task) = timeout(PROMPT, async {
        tokio::select! {
            res = &mut task_a => Ok::<_, Box<dyn std::error::Error + Send + Sync>>((res??, task_b)),
            res = &mut task_b => Ok((res??, task_a)),
        }
    })
    .await??;
    let pending: Value = serde_json::from_slice(&pending_bytes)?;
    assert!(
        is_pending_answer(&pending),
        "expected pending unavailable: {pending}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let _resumed = resume_tx.send(());
    let completed: Value = serde_json::from_slice(&timeout(PROMPT, winner_task).await???)?;
    assert_eq!(
        completed.pointer("/result/type").and_then(Value::as_str),
        Some("space_left"),
        "{completed}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let replayed: Value = serde_json::from_slice(&timeout(PROMPT, client.call(&command)).await??)?;
    assert_eq!(replayed, completed);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    server.cancel().await?;
    router.shutdown().await?;
    timeout(PROMPT, member.shutdown()).await??;
    Ok(())
}
