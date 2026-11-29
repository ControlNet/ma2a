use std::{
    fs,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use ma2a_core::ProtocolError;
use ma2a_store::StoreConfig;
use zeroize::Zeroizing;

use super::{WebAuthService, WebLifecycle, WebRuntimeDependencies};
use crate::{
    ipc::{IpcPaths, LocalApiClient},
    web::{PasswordAction, SystemClock, WebAssets, WebAuthConfig},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
static NEXT_STATE: AtomicU64 = AtomicU64::new(0);

struct TempState(PathBuf);

impl TempState {
    fn new(name: &str) -> TestResult<Self> {
        let serial = NEXT_STATE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ma2a-web-lifecycle-{name}-{}-{serial}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        }
        #[cfg(windows)]
        ma2a_store::protect_private_directory(&path, "test state directory")?;
        Ok(Self(path))
    }
}

impl Drop for TempState {
    fn drop(&mut self) {
        let _removed = fs::remove_dir_all(&self.0);
    }
}

async fn setup_web(name: &str) -> TestResult<(TempState, WebLifecycle)> {
    let state = TempState::new(name)?;
    let auth = WebAuthService::open(
        StoreConfig::new(&state.0),
        Arc::new(SystemClock),
        WebAuthConfig::default(),
    )
    .await?;
    auth.change_password(
        PasswordAction::Set,
        Zeroizing::new("web-lifecycle-passphrase-9!".to_owned()),
    )
    .await?;
    let client = LocalApiClient::new(IpcPaths::new(&state.0)?);
    let dependencies = WebRuntimeDependencies::new(
        auth.clone(),
        WebAssets::new(&[("index.html", b"ok")]),
        client,
    );
    Ok((state, WebLifecycle::new(auth, dependencies)))
}

fn set_forced_only_v6(web: &WebLifecycle, value: Option<bool>) {
    *web.forced_only_v6
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = value;
}

fn bound_addr(status: &crate::api::UiStatusView) -> TestResult<SocketAddr> {
    let url = status.url.as_deref().ok_or("missing Web UI url")?;
    Ok(url.trim_start_matches("http://").parse()?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_dual_stack_wildcard_stops_before_ipv4_replacement_when_prospective_is_ipv6_only()
-> TestResult {
    let (_state, web) = setup_web("dual-stack-to-v4-prospective-v6only").await?;
    set_forced_only_v6(&web, Some(false));
    let wildcard = bound_addr(&web.start("::", 0).await?)?;
    assert_eq!(wildcard.ip(), std::net::IpAddr::V6(Ipv6Addr::UNSPECIFIED));

    set_forced_only_v6(&web, Some(true));
    let replaced = bound_addr(&web.start("127.0.0.1", wildcard.port()).await?)?;
    assert_eq!(
        replaced,
        SocketAddr::from((Ipv4Addr::LOCALHOST, wildcard.port()))
    );
    drop(tokio::net::TcpStream::connect(replaced).await?);
    let _stopped = web.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_ipv6_only_wildcard_survives_occupied_ipv4_replacement_when_prospective_is_dual_stack()
-> TestResult {
    let (_state, web) = setup_web("ipv6-only-occupied-v4").await?;
    set_forced_only_v6(&web, Some(true));
    let wildcard = bound_addr(&web.start("::", 0).await?)?;
    assert_eq!(wildcard.ip(), std::net::IpAddr::V6(Ipv6Addr::UNSPECIFIED));

    let occupied_v4 = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, wildcard.port()))?;
    set_forced_only_v6(&web, Some(false));
    let err = web
        .start("127.0.0.1", wildcard.port())
        .await
        .expect_err("occupied IPv4 replacement must fail");
    assert_eq!(err, ProtocolError::UNAVAILABLE);

    assert_eq!(bound_addr(&web.status().await)?, wildcard);
    drop(tokio::net::TcpStream::connect((Ipv6Addr::LOCALHOST, wildcard.port())).await?);
    drop(occupied_v4);
    let _stopped = web.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_ipv4_survives_occupied_ipv6_only_wildcard_and_stops_for_dual_stack_wildcard()
-> TestResult {
    let (_state, web) = setup_web("v4-to-wildcard").await?;
    let ipv4 = bound_addr(&web.start("127.0.0.1", 0).await?)?;

    let occupied_v6 = {
        let socket = tokio::net::TcpSocket::new_v6()?;
        #[cfg(unix)]
        socket.set_reuseaddr(true)?;
        rustix::net::sockopt::set_ipv6_v6only(&socket, true)?;
        socket.bind((Ipv6Addr::UNSPECIFIED, ipv4.port()).into())?;
        socket.listen(1024)?
    };
    set_forced_only_v6(&web, Some(true));
    let err = web
        .start("::", ipv4.port())
        .await
        .expect_err("occupied IPv6-only wildcard must fail");
    assert_eq!(err, ProtocolError::UNAVAILABLE);
    assert_eq!(bound_addr(&web.status().await)?, ipv4);
    drop(tokio::net::TcpStream::connect(ipv4).await?);

    drop(occupied_v6);
    set_forced_only_v6(&web, Some(false));
    let wildcard = bound_addr(&web.start("::", ipv4.port()).await?)?;
    assert_eq!(
        wildcard,
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, ipv4.port()))
    );
    drop(tokio::net::TcpStream::connect((Ipv6Addr::LOCALHOST, ipv4.port())).await?);
    let _stopped = web.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipv4_loopback_transitions_to_mapped_ipv4_and_mapped_wildcard_when_ipv6_is_only_v6()
-> TestResult {
    let (_state, web) = setup_web("v4-to-mapped-only-v6").await?;
    let ipv4 = bound_addr(&web.start("127.0.0.1", 0).await?)?;

    set_forced_only_v6(&web, Some(true));
    let mapped_loopback = bound_addr(&web.start("::ffff:127.0.0.1", ipv4.port()).await?)?;
    assert_eq!(mapped_loopback, ipv4);
    drop(tokio::net::TcpStream::connect(ipv4).await?);

    let mapped_wildcard = bound_addr(&web.start("::ffff:0.0.0.0", ipv4.port()).await?)?;
    assert_eq!(
        mapped_wildcard,
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, ipv4.port()))
    );
    drop(tokio::net::TcpStream::connect(ipv4).await?);
    let _stopped = web.stop().await;
    Ok(())
}

#[test]
fn resolved_native_ipv6_scope_and_flow_info_survive_listener_preparation() -> TestResult {
    let scoped = SocketAddr::V6(std::net::SocketAddrV6::new(
        "fe80::1234".parse()?,
        8443,
        0x1_2345,
        7,
    ));
    let normalized = ma2a_net::canonical_socket_addr(scoped);
    assert_eq!(normalized, scoped);
    let prepared = super::socket::prepare_listeners(&[normalized], None)?;
    assert_eq!(prepared.len(), 1);
    assert_eq!(prepared.first().map(|listener| listener.addr), Some(scoped));
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_link_local_replacement_with_unavailable_destination_keeps_original_reachable()
-> TestResult {
    let Some((ip, scope_id, unavailable_scope)) =
        crate::actor::relay_server::find_bindable_link_local_pair()
    else {
        return Ok(());
    };
    let (_state, web) = setup_web("scoped-link-local-unavailable").await?;
    let initial_host = format!("{ip}%{scope_id}");
    let bound = bound_addr(&web.start(&initial_host, 0).await?)?;
    assert_eq!(
        bound,
        SocketAddr::V6(std::net::SocketAddrV6::new(ip, bound.port(), 0, scope_id))
    );
    drop(tokio::net::TcpStream::connect(bound).await?);

    let unavailable_host = format!("{ip}%{unavailable_scope}");
    let err = web
        .start(&unavailable_host, bound.port())
        .await
        .expect_err("unavailable scoped link-local replacement must fail");
    assert_eq!(err, ProtocolError::UNAVAILABLE);
    assert_eq!(bound_addr(&web.status().await)?, bound);
    drop(tokio::net::TcpStream::connect(bound).await?);

    let _stopped = web.stop().await;
    Ok(())
}
