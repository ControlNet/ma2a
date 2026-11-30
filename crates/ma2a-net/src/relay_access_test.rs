use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use iroh_base::{EndpointId as IrohEndpointId, SecretKey};
use iroh_relay::server::{Access, AccessControl as _, ClientRequest, ConnectionId};

use super::{
    DELAYED_DISCONNECT_DELAY, DisconnectClients, PrivateRelayAccess, apply_space_authorizations,
};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
type DisconnectLog = Arc<Mutex<Vec<(IrohEndpointId, Option<ConnectionId>)>>>;

#[derive(Clone, Debug, Default)]
struct ControlledClients {
    registered: Arc<Mutex<HashSet<(IrohEndpointId, ConnectionId)>>>,
    disconnected: DisconnectLog,
}

impl ControlledClients {
    fn register(&self, endpoint_id: IrohEndpointId, connection_id: ConnectionId) {
        if let Ok(mut registered) = self.registered.lock() {
            registered.insert((endpoint_id, connection_id));
        }
    }

    fn is_registered(&self, endpoint_id: IrohEndpointId, connection_id: ConnectionId) -> bool {
        self.registered
            .lock()
            .is_ok_and(|registered| registered.contains(&(endpoint_id, connection_id)))
    }

    fn disconnect_calls(&self) -> Vec<(IrohEndpointId, Option<ConnectionId>)> {
        self.disconnected
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default()
    }
}

impl DisconnectClients for ControlledClients {
    fn disconnect(&self, endpoint_id: IrohEndpointId, connection_id: Option<ConnectionId>) -> bool {
        let found = connection_id.map_or_else(
            || {
                self.registered.lock().is_ok_and(|mut registered| {
                    let before = registered.len();
                    registered.retain(|(registered_id, _)| *registered_id != endpoint_id);
                    registered.len() != before
                })
            },
            |id| {
                self.registered
                    .lock()
                    .is_ok_and(|mut registered| registered.remove(&(endpoint_id, id)))
            },
        );
        if found && let Ok(mut calls) = self.disconnected.lock() {
            calls.push((endpoint_id, connection_id));
        }
        found
    }
}

fn test_authorization(
    member: &SecretKey,
    marker: u8,
) -> Result<ma2a_core::SpaceAuthorizationView, Box<dyn std::error::Error + Send + Sync>> {
    let authority = ma2a_core::SpaceAuthoritySecret::from_bytes([marker.wrapping_add(0x10); 32]);
    let member = ma2a_core::SpaceMemberV1::new(
        member.public().into(),
        format!("member-{marker:02x}"),
        ma2a_core::MemberCapabilities::new(true, true),
    )?;
    let genesis = ma2a_core::SpaceGenesisV1::new(
        ma2a_core::SpaceGenesisIdentity::new(
            [marker.wrapping_add(1); 32],
            1,
            authority.public_key(),
        )?,
        ma2a_core::SpaceGenesisOwner::new(member, ma2a_core::SpacePolicyV1::phase_one_default()),
    )
    .sign(&authority)?;
    Ok(ma2a_core::SpaceAuthorizationView::from_chain(
        &ma2a_core::SpaceChain::from_genesis(genesis)?,
    ))
}

fn test_request(
    member: &SecretKey,
) -> Result<ClientRequest, Box<dyn std::error::Error + Send + Sync>> {
    let (parts, ()) = http::Request::builder()
        .uri("http://localhost/relay")
        .body(())?
        .into_parts();
    Ok(ClientRequest::new(
        member.public(),
        iroh_relay::http::ProtocolVersion::V2,
        parts,
    ))
}

#[tokio::test(start_paused = true)]
async fn connected_revoked_client_is_disconnected_immediately() -> TestResult {
    let member = SecretKey::from_bytes(&[0x90; 32]);
    let authorization = test_authorization(&member, 0x90)?;
    let access = PrivateRelayAccess::new(member.public().into(), &[authorization.space_id()]);
    let clients = ControlledClients::default();
    access.replace_from_spaces(std::slice::from_ref(&authorization));
    let request = test_request(&member)?;
    let connection_id = request.connection_id();
    assert_eq!(access.on_connect(&request).await, Access::Allow);
    clients.register(member.public(), connection_id);

    apply_space_authorizations(&access, &clients, &[]);

    assert!(!clients.is_registered(member.public(), connection_id));
    assert_eq!(
        clients.disconnect_calls(),
        vec![(member.public(), Some(connection_id))]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn revoked_mid_handshake_client_is_disconnected_after_delay() -> TestResult {
    let member = SecretKey::from_bytes(&[0x91; 32]);
    let authorization = test_authorization(&member, 0x91)?;
    let access = PrivateRelayAccess::new(member.public().into(), &[authorization.space_id()]);
    let clients = ControlledClients::default();
    access.replace_from_spaces(std::slice::from_ref(&authorization));
    let request = test_request(&member)?;
    let connection_id = request.connection_id();
    assert_eq!(access.on_connect(&request).await, Access::Allow);

    apply_space_authorizations(&access, &clients, &[]);
    tokio::task::yield_now().await;
    clients.register(member.public(), connection_id);
    assert!(clients.is_registered(member.public(), connection_id));

    tokio::time::advance(DELAYED_DISCONNECT_DELAY + Duration::from_millis(1)).await;
    tokio::task::yield_now().await;

    assert!(!clients.is_registered(member.public(), connection_id));
    assert_eq!(
        clients.disconnect_calls(),
        vec![(member.public(), Some(connection_id))]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn readmitted_mid_handshake_client_is_not_disconnected_after_delay() -> TestResult {
    let member = SecretKey::from_bytes(&[0x92; 32]);
    let authorization = test_authorization(&member, 0x92)?;
    let access = PrivateRelayAccess::new(member.public().into(), &[authorization.space_id()]);
    let clients = ControlledClients::default();
    access.replace_from_spaces(std::slice::from_ref(&authorization));
    let request = test_request(&member)?;
    let connection_id = request.connection_id();
    assert_eq!(access.on_connect(&request).await, Access::Allow);

    apply_space_authorizations(&access, &clients, &[]);
    tokio::task::yield_now().await;
    apply_space_authorizations(&access, &clients, &[authorization]);
    clients.register(member.public(), connection_id);

    tokio::time::advance(DELAYED_DISCONNECT_DELAY + Duration::from_millis(100)).await;
    tokio::task::yield_now().await;

    assert!(clients.is_registered(member.public(), connection_id));
    assert!(clients.disconnect_calls().is_empty());
    Ok(())
}
