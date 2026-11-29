use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use axum::{
    body::Body,
    extract::connect_info::MockConnectInfo,
    http::{Request, StatusCode},
};
use ma2a_store::StoreConfig;
use tower::ServiceExt as _;

use crate::web::{
    SystemClock, WebAssets, WebAuthConfig, WebAuthService, WebServerConfig, build_router,
    router::WebBinding,
};

pub(super) struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) async fn open_test_auth()
-> Result<(TempDir, WebAuthService), Box<dyn std::error::Error + Send + Sync>> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = TempDir(std::env::temp_dir().join(format!(
        "ma2a-web-headers-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )));
    std::fs::create_dir(&dir.0)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o700))?;
    }
    let auth = WebAuthService::open(
        StoreConfig::new(&dir.0),
        Arc::new(SystemClock),
        WebAuthConfig::default(),
    )
    .await?;
    Ok((dir, auth))
}

pub(super) async fn send_guard_request_on_port(
    auth: WebAuthService,
    (binding, port): (Option<(&str, &str)>, u16),
    (peer, host): (&str, &str),
) -> Result<StatusCode, Box<dyn std::error::Error + Send + Sync>> {
    let binding = binding
        .map(|(bind_host, addr)| {
            Ok::<_, std::net::AddrParseError>(Arc::new(WebBinding {
                host: bind_host.to_owned(),
                address: addr.parse()?,
            }))
        })
        .transpose()?;
    let config = WebServerConfig {
        binding,
        ..WebServerConfig::default()
    };
    let router = build_router(auth, WebAssets::new(&[]), config, port)
        .layer(MockConnectInfo(peer.parse::<SocketAddr>()?));
    let request = Request::builder()
        .uri("/api/v1/web/auth/state")
        .header("host", host)
        .body(Body::empty())?;
    Ok(router.oneshot(request).await?.status())
}

async fn send_guard_request(
    auth: WebAuthService,
    binding: Option<(&str, &str)>,
    (peer, host): (&str, &str),
) -> Result<StatusCode, Box<dyn std::error::Error + Send + Sync>> {
    send_guard_request_on_port(auth, (binding, 43_210), (peer, host)).await
}

#[tokio::test]
async fn mapped_ipv4_addresses_canonicalize_in_host_and_loopback_guards()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (_dir, auth) = open_test_auth().await?;

    let cases = [
        (
            Some(("0.0.0.0", "[::ffff:0.0.0.0]:43210")),
            "127.0.0.1:12345",
            "127.0.0.1:43210",
            StatusCode::OK,
        ),
        (
            Some(("0.0.0.0", "[::ffff:0.0.0.0]:43210")),
            "127.0.0.1:12345",
            "example.test:43210",
            StatusCode::OK,
        ),
        (
            Some(("mapped-loopback", "[::ffff:127.0.0.1]:43210")),
            "[::ffff:127.0.0.1]:12345",
            "127.0.0.1:43210",
            StatusCode::OK,
        ),
        (
            Some(("ipv4-loopback", "127.0.0.1:43210")),
            "[::ffff:127.0.0.1]:12345",
            "[::ffff:127.0.0.1]:43210",
            StatusCode::OK,
        ),
        (
            Some(("mapped-loopback", "[::ffff:127.0.0.1]:43210")),
            "192.0.2.1:12345",
            "mapped-loopback:43210",
            StatusCode::FORBIDDEN,
        ),
        (
            None,
            "[::ffff:127.0.0.1]:12345",
            "127.0.0.1:43210",
            StatusCode::OK,
        ),
        (
            None,
            "[::ffff:192.0.2.1]:12345",
            "127.0.0.1:43210",
            StatusCode::FORBIDDEN,
        ),
    ];
    for (binding, peer, host, expected) in cases {
        assert_eq!(
            send_guard_request(auth.clone(), binding, (peer, host)).await?,
            expected,
            "binding={binding:?}, peer={peer}, host={host}"
        );
    }
    Ok(())
}
