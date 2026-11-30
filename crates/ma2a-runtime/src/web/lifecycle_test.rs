use std::{
    fs,
    net::{Ipv4Addr, SocketAddr},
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
        ma2a_store::create_private_directory(&path)?;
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

fn bound_addr(status: &crate::api::UiStatusView) -> TestResult<SocketAddr> {
    let url = status.url.as_deref().ok_or("missing Web UI url")?;
    Ok(url.trim_start_matches("http://").parse()?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui_start_on_new_port_and_same_port_ends_with_one_listener_serving() -> TestResult {
    let (_state, web) = setup_web("restart-new-and-same-port").await?;

    let first = bound_addr(&web.start("127.0.0.1", 0).await?)?;
    drop(tokio::net::TcpStream::connect(first).await?);

    // Moving to a new port stops the previous listener and serves only on the new one.
    let second = bound_addr(&web.start("127.0.0.1", 0).await?)?;
    assert_ne!(second, first);
    assert_eq!(bound_addr(&web.status().await)?, second);
    drop(tokio::net::TcpStream::connect(second).await?);
    assert!(tokio::net::TcpStream::connect(first).await.is_err());

    // Restarting on the same port retries after stopping the old listener.
    let restarted = bound_addr(&web.start("127.0.0.1", second.port()).await?)?;
    assert_eq!(restarted, second);
    assert_eq!(bound_addr(&web.status().await)?, second);
    drop(tokio::net::TcpStream::connect(second).await?);

    // IPv4-mapped loopback and wildcard normalize to IPv4 and replace cleanly on the same port.
    let mapped = bound_addr(&web.start("::ffff:127.0.0.1", second.port()).await?)?;
    assert_eq!(mapped, second);
    drop(tokio::net::TcpStream::connect(second).await?);

    let wildcard = bound_addr(&web.start("::ffff:0.0.0.0", second.port()).await?)?;
    assert_eq!(
        wildcard,
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, second.port()))
    );
    drop(tokio::net::TcpStream::connect(second).await?);

    // A non-AddrInUse bind failure leaves the running listener up.
    let err = web
        .start("203.0.113.1", second.port())
        .await
        .expect_err("non-local address must fail");
    assert_eq!(err, ProtocolError::UNAVAILABLE);
    assert_eq!(bound_addr(&web.status().await)?, wildcard);
    drop(tokio::net::TcpStream::connect(second).await?);

    let stopped = web.stop().await;
    assert!(stopped.url.is_none());
    assert!(tokio::net::TcpStream::connect(second).await.is_err());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_ipv6_hosts_are_refused_as_invalid_input() -> TestResult {
    let (_state, web) = setup_web("scoped-ipv6-refused").await?;
    for host in [
        "fe80::1%2",
        "fe80::1%eth0",
        "fe80::1%",
        "[fe80::1%2]",
        "::1%2",
    ] {
        let err = web
            .start(host, 0)
            .await
            .expect_err("scoped IPv6 host must be refused at lifecycle");
        assert_eq!(err, ProtocolError::INVALID_INPUT, "{host}");
    }
    let _stopped = web.stop().await;
    Ok(())
}
