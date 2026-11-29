//! Scripted authority responses: status 255, response loss, definite REJECTED, and malformed OK.
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use iroh::{
    Endpoint, RelayMode,
    endpoint::{Connection, presets},
    protocol::{AcceptError, ProtocolHandler, Router},
};
use ma2a_core::SpaceAuthorizationView;
use ma2a_net::{AddressPublishRequest, AddressPublisher, ENROLLMENT_ALPN};
use ma2a_store::{KeyKind, KeyReference, KeyStore, Repository};
use tokio::time::timeout;

use super::{PROMPT, enroll_pair, leave_command, serve_member, *};

#[derive(Clone, Debug)]
struct ScriptedDeparture {
    calls: Arc<AtomicUsize>,
    responses: Arc<Vec<Option<u8>>>,
}

impl ProtocolHandler for ScriptedDeparture {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let (mut send, mut receive) = connection.accept_bi().await?;
        let _request = receive.read_to_end(4096).await.map_err(io::Error::other)?;
        let index = self.calls.fetch_add(1, Ordering::Relaxed);
        match self.responses.get(index).copied().flatten() {
            Some(0) => {
                send.write_all(&[0, 0, 1, 0, 0, 0, 1, 0xff])
                    .await
                    .map_err(io::Error::other)?;
                send.finish().map_err(io::Error::other)?;
                connection.closed().await;
            }
            Some(status) => {
                send.write_all(&[status, 0, 0])
                    .await
                    .map_err(io::Error::other)?;
                send.finish().map_err(io::Error::other)?;
                connection.closed().await;
            }
            None => connection.close(1_u8.into(), b"lost"),
        }
        Ok(())
    }
}

async fn start_scripted_member(
    responses: Vec<Option<u8>>,
) -> TestResult<(
    TempState,
    Runtime,
    LiveServer,
    LocalApiClient,
    ma2a_core::SpaceId,
    Router,
    Arc<AtomicUsize>,
)> {
    let owner_state = TempState::new_named("leave-script-owner")?;
    let member_state = TempState::new_named("leave-script-member")?;
    let (owner, member, space) = enroll_pair(&owner_state, &member_state, 0xb3).await?;
    owner.shutdown().await?;

    let protected = KeyStore::open(&owner_state.0)?.read(
        KeyKind::Endpoint,
        &KeyReference::parse("endpoint-identity-v1")?,
    )?;
    let owner_secret = iroh::SecretKey::from_bytes(&<[u8; 32]>::try_from(protected.as_ref())?);
    let calls = Arc::new(AtomicUsize::new(0));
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
            ScriptedDeparture {
                calls: Arc::clone(&calls),
                responses: Arc::new(responses),
            },
        )
        .spawn();
    let member_config = StoreConfig::new(&member_state.0);
    let mut repo = Repository::open(&member_config)?;
    let chain = repo
        .load_space_chain(space)?
        .ok_or("member chain missing")?;
    let auth = SpaceAuthorizationView::from_chain(&chain);
    let now_ms = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis(),
    )?;
    AddressPublisher::new(owner_secret, mock_addr)?.publish(
        &mut repo,
        AddressPublishRequest::new(&auth, now_ms).force_advance(),
    )?;
    drop(repo);
    member.shutdown().await?;
    let member = Runtime::start(member_config).await?;
    let (server, client) = serve_member(&member_state, &member).await?;
    Ok((member_state, member, server, client, space, router, calls))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_255_and_response_loss_report_unreachable_and_stay_fenced() -> TestResult {
    // Given: a member enrolled in a Space whose authority now runs a scripted handler.
    let (_member_state, member, server, client, space, router, calls) =
        start_scripted_member(vec![Some(255), None, Some(1), Some(2), Some(0)]).await?;

    // When / Then (1): authority status 255 reports unavailable (unknown outcome), not conflict.
    let cmd_255 = leave_command(space, "b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4")?;
    let id_255 = cmd_255.request_id().ok_or("request id missing")?;
    let resp_255: serde_json::Value =
        serde_json::from_slice(&timeout(PROMPT, client.call(&cmd_255)).await??)?;
    assert_eq!(
        resp_255.get("error").and_then(serde_json::Value::as_str),
        Some(ProtocolError::UNAVAILABLE.name()),
        "status 255 must report unavailable rather than rejected: {resp_255}"
    );
    assert!(member.handle().mutation_replay(id_255).await?.is_some());

    // When / Then (2): actual response loss reports unavailable and stays fenced on retry.
    let cmd_lost = leave_command(space, "b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5")?;
    let id_lost = cmd_lost.request_id().ok_or("request id missing")?;
    let resp_lost: serde_json::Value =
        serde_json::from_slice(&timeout(PROMPT, client.call(&cmd_lost)).await??)?;
    assert_eq!(
        resp_lost.get("error").and_then(serde_json::Value::as_str),
        Some(ProtocolError::UNAVAILABLE.name()),
        "{resp_lost}"
    );
    assert!(member.handle().mutation_replay(id_lost).await?.is_some());
    let replayed: serde_json::Value =
        serde_json::from_slice(&timeout(PROMPT, client.call(&cmd_lost)).await??)?;
    assert_eq!(replayed, resp_lost);
    assert_eq!(calls.load(Ordering::Relaxed), 2);

    // When / Then (3): authority status 1 reports conflict with no warning and no replay row.
    let cmd_rej = leave_command(space, "b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6")?;
    let id_rej = cmd_rej.request_id().ok_or("request id missing")?;
    let resp_rej: serde_json::Value =
        serde_json::from_slice(&timeout(PROMPT, client.call(&cmd_rej)).await??)?;
    assert_eq!(
        resp_rej.get("error").and_then(serde_json::Value::as_str),
        Some(ProtocolError::CONFLICT.name()),
        "{resp_rej}"
    );
    assert_eq!(resp_rej.get("remediation"), Some(&serde_json::Value::Null));
    assert_eq!(member.handle().mutation_replay(id_rej).await?, None);

    // And (4): unknown status (2) and invalid OK pages (0) stay indeterminate and fenced.
    for req in [
        "b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7",
        "b8b8b8b8b8b8b8b8b8b8b8b8b8b8b8b8",
    ] {
        let cmd = leave_command(space, req)?;
        let id = cmd.request_id().ok_or("request id missing")?;
        let resp: serde_json::Value =
            serde_json::from_slice(&timeout(PROMPT, client.call(&cmd)).await??)?;
        assert_eq!(
            resp.get("error").and_then(serde_json::Value::as_str),
            Some(ProtocolError::CONFLICT.name()),
            "{resp}"
        );
        assert!(
            resp.get("remediation")
                .and_then(serde_json::Value::as_str)
                .is_some()
        );
        assert!(member.handle().mutation_replay(id).await?.is_some());
    }

    server.cancel().await?;
    router.shutdown().await?;
    timeout(PROMPT, member.shutdown()).await??;
    Ok(())
}
