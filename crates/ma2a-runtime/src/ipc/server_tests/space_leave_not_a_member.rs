//! Pre-send `NOT_A_MEMBER` has no effect and releases `RequestId`; post-OK `NOT_A_MEMBER` stays fenced.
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
    EndpointId, EnrollmentPage, RequestId, SpaceAuthorizationView, SpaceChain, SpaceId,
    SpaceManifestMembership, SpaceRevocationV1,
};
use ma2a_net::{AddressPublishRequest, AddressPublisher, ENROLLMENT_ALPN};
use ma2a_store::{KeyKind, KeyReference, KeyStore, OwnedSpaceUpdate, Repository};
use tokio::{sync::oneshot, time::timeout};

use super::{PROMPT, enroll_pair, leave_command, serve_member, *};
use crate::{SpaceDepartureErrorCode, departure_actor::leave_test_hook};

type Gate = (oneshot::Sender<()>, oneshot::Receiver<()>);

#[derive(Clone, Debug)]
struct GatedOkDeparture {
    calls: Arc<AtomicUsize>,
    pages: Arc<Vec<Vec<u8>>>,
    gate: Arc<Mutex<Option<Gate>>>,
}

impl ProtocolHandler for GatedOkDeparture {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let (mut send, mut receive) = connection.accept_bi().await?;
        let _request = receive.read_to_end(4096).await.map_err(io::Error::other)?;
        self.calls.fetch_add(1, Ordering::Relaxed);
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
    Ok(u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis(),
    )?)
}

fn sign_member_removal(
    owner_config: &StoreConfig,
    space: SpaceId,
    member_id: EndpointId,
) -> TestResult<(SpaceChain, Vec<Vec<u8>>)> {
    let mut repo = Repository::open(owner_config)?;
    let chain = repo.load_space_chain(space)?.ok_or("owner chain missing")?;
    let members = chain
        .members()
        .iter()
        .filter(|entry| entry.endpoint_id() != member_id)
        .cloned()
        .collect::<Vec<_>>();
    let mut revocations = chain.revocations().to_vec();
    revocations.push(SpaceRevocationV1::new(member_id));
    revocations.sort_by_key(|revocation| revocation.endpoint_id());
    let advanced = repo
        .advance_owned_space(&OwnedSpaceUpdate::new(
            space,
            now_ms()?,
            SpaceManifestMembership::new(members, revocations),
        ))?
        .chain()
        .clone();
    let pages = EnrollmentPage::paginate(&advanced)?
        .iter()
        .map(EnrollmentPage::encode)
        .collect::<Result<Vec<_>, _>>()?;
    Ok((advanced, pages))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_send_not_a_member_releases_request_id_without_effects() -> TestResult {
    // Given: an owner and member enrolled in a Space, with the member served over IPC.
    let owner_state = TempState::new_named("leave-presend-owner")?;
    let member_state = TempState::new_named("leave-presend-member")?;
    let (owner, member, space) = enroll_pair(&owner_state, &member_state, 0xc1).await?;
    let (server, client) = serve_member(&member_state, &member).await?;

    // Pause IPC space_leave after snapshot() sees the Space and before departure_target runs.
    let (arrived, resume) = leave_test_hook::pause_once(space);
    let ipc_req_hex = "c2".repeat(16);
    let command = leave_command(space, &ipc_req_hex)?;
    let ipc_request_id = command.request_id().ok_or("request id missing")?;
    let client_for_leave = LocalApiClient::new(IpcPaths::new(&member_state.0)?);
    let in_flight = tokio::spawn(async move { client_for_leave.call(&command).await });
    timeout(PROMPT, arrived).await??;

    // When: the member leaves concurrently before the paused IPC request reaches departure_target.
    timeout(
        PROMPT,
        member
            .handle()
            .leave_space(space, RequestId::try_from([0xc3; 16].as_slice())?),
    )
    .await??;
    let _resumed = resume.send(());
    let response: serde_json::Value = serde_json::from_slice(&timeout(PROMPT, in_flight).await???)?;

    // Then: pre-send NOT_A_MEMBER maps to not_found with no remediation and no replay fence.
    assert_eq!(
        response.get("error").and_then(serde_json::Value::as_str),
        Some(ProtocolError::NOT_FOUND.name()),
        "{response}"
    );
    assert_eq!(
        response.get("remediation"),
        Some(&serde_json::Value::Null),
        "{response}"
    );
    assert_eq!(member.handle().mutation_replay(ipc_request_id).await?, None);

    // The released request ID can be reused for another mutation.
    let create = api::decode_command(&serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "operation": "space_create",
        "request_id": ipc_req_hex,
        "name": "after-presend-not-a-member",
    }))?)?;
    let created: serde_json::Value =
        serde_json::from_slice(&timeout(PROMPT, client.call(&create)).await??)?;
    assert_eq!(created.get("error"), None, "{created}");

    // Direct leave_space also marks pre-send NOT_A_MEMBER as having no effects.
    let direct = timeout(
        PROMPT,
        member
            .handle()
            .leave_space(space, RequestId::try_from([0xc4; 16].as_slice())?),
    )
    .await?
    .err()
    .ok_or("leaving an already-left Space must fail with NOT_A_MEMBER")?;
    assert_eq!(direct.code(), SpaceDepartureErrorCode::NOT_A_MEMBER);
    assert!(
        direct.is_no_effect(),
        "pre-send NOT_A_MEMBER must be no-effect"
    );

    server.cancel().await?;
    timeout(PROMPT, owner.shutdown()).await??;
    timeout(PROMPT, member.shutdown()).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_ok_not_a_member_stays_indeterminate_and_fenced() -> TestResult {
    // Given: a member enrolled in a Space whose authority holds a valid removal reply at a gate.
    let owner_state = TempState::new_named("leave-postok-owner")?;
    let member_state = TempState::new_named("leave-postok-member")?;
    let (owner, member, space) = enroll_pair(&owner_state, &member_state, 0xc5).await?;
    let member_id = member.handle().status().await?.endpoint_id();
    timeout(PROMPT, owner.shutdown()).await??;
    let (advanced, pages) =
        sign_member_removal(&StoreConfig::new(&owner_state.0), space, member_id)?;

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
    let router = Router::builder(mock)
        .accept(
            ENROLLMENT_ALPN,
            GatedOkDeparture {
                calls: Arc::clone(&calls),
                pages: Arc::new(pages),
                gate: Arc::new(Mutex::new(Some((arrived_tx, resume_rx)))),
            },
        )
        .spawn();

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
    let member = Runtime::start(member_config.clone()).await?;
    let (server, client) = serve_member(&member_state, &member).await?;

    // When: space_leave reaches the authority, the member is removed locally before OK arrives.
    let command = leave_command(space, &"c6".repeat(16))?;
    let request_id = command.request_id().ok_or("request id missing")?;
    let client_for_leave = LocalApiClient::new(IpcPaths::new(&member_state.0)?);
    let cmd_for_leave = command.clone();
    let in_flight = tokio::spawn(async move { client_for_leave.call(&cmd_for_leave).await });
    timeout(PROMPT, arrived_rx).await??;

    let persisted = Repository::open(&member_config)?.persist_space_chain(&advanced)?;
    assert_eq!(persisted.error(), None);
    let _resumed = resume_tx.send(());
    let response: serde_json::Value = serde_json::from_slice(&timeout(PROMPT, in_flight).await???)?;

    // Then: post-OK NOT_A_MEMBER stays indeterminate with side-effect remediation and a fence.
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        response.get("error").and_then(serde_json::Value::as_str),
        Some(ProtocolError::NOT_FOUND.name()),
        "{response}"
    );
    let remediation = response
        .get("remediation")
        .and_then(serde_json::Value::as_str)
        .ok_or("post-OK NOT_A_MEMBER must carry side-effect remediation")?;
    assert!(
        remediation.contains("mutation outcome may include side effects"),
        "{response}"
    );
    assert!(member.handle().mutation_replay(request_id).await?.is_some());

    // Replaying the fenced request returns the same response without dialing the authority again.
    let replayed: serde_json::Value =
        serde_json::from_slice(&timeout(PROMPT, client.call(&command)).await??)?;
    assert_eq!(replayed, response);
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    server.cancel().await?;
    router.shutdown().await?;
    timeout(PROMPT, member.shutdown()).await??;
    Ok(())
}
