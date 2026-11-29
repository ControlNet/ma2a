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

use crate::{
    api::UiStatusView,
    web::{
        SystemClock, WebAssets, WebAuthConfig, WebAuthService, WebServerConfig, build_router,
        router::WebBinding,
    },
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

async fn send_same_origin_login(
    auth: WebAuthService,
    binding: (&str, &str),
    (peer, host, origin): (&str, &str, &str),
) -> Result<StatusCode, Box<dyn std::error::Error + Send + Sync>> {
    let port = 43_210;
    let binding = Arc::new(WebBinding {
        host: binding.0.to_owned(),
        address: binding.1.parse()?,
    });
    let config = WebServerConfig {
        binding: Some(binding),
        ..WebServerConfig::default()
    };
    let router = build_router(auth, WebAssets::new(&[]), config, port)
        .layer(MockConnectInfo(peer.parse::<SocketAddr>()?));
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/web/auth/login")
        .header("host", host)
        .header("origin", origin)
        .header("sec-fetch-site", "same-origin")
        .body(Body::empty())?;
    Ok(router.oneshot(request).await?.status())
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

#[test]
fn ui_status_view_percent_encodes_scoped_ipv6_zone()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let scoped: SocketAddr = "[fe80::1234%2]:43210".parse()?;
    assert_eq!(
        UiStatusView::new(Some(scoped)).url.as_deref(),
        Some("http://[fe80::1234%252]:43210")
    );
    let unscoped: SocketAddr = "[::1]:43210".parse()?;
    assert_eq!(
        UiStatusView::new(Some(unscoped)).url.as_deref(),
        Some("http://[::1]:43210")
    );
    Ok(())
}

#[tokio::test]
async fn scoped_link_local_host_and_same_origin_accept_rfc6874_zones_for_bound_ip()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (_dir, auth) = open_test_auth().await?;
    let peer = "[fe80::55%2]:50000";

    for binding_host in ["fe80::1234%2", "fe80::1234%eth0"] {
        let binding = (binding_host, "[fe80::1234%2]:43210");
        for host in [
            "[fe80::1234%252]:43210",
            "[fe80::1234%255]:43210",
            "[fe80::0:1234%252]:43210",
            "[fe80::1234%2]:43210",
            "[fe80::1234]:43210",
        ] {
            assert_eq!(
                send_guard_request(auth.clone(), Some(binding), (peer, host)).await?,
                StatusCode::OK,
                "binding_host={binding_host}, host={host}"
            );
        }
        for rejected in [
            "[fe80::9999%252]:43210",
            "[fe80::1234%25]:43210",
            "[fe80::1234%]:43210",
            "[::1%252]:43210",
        ] {
            assert_eq!(
                send_guard_request(auth.clone(), Some(binding), (peer, rejected)).await?,
                StatusCode::FORBIDDEN,
                "binding_host={binding_host}, rejected={rejected}"
            );
        }

        // Empty body reaches JSON deserialization (422) when same-origin passes.
        assert_eq!(
            send_same_origin_login(
                auth.clone(),
                binding,
                (peer, "[fe80::1234]:43210", "http://[fe80::1234%252]:43210"),
            )
            .await?,
            StatusCode::UNPROCESSABLE_ENTITY,
            "binding_host={binding_host} stripped host + scoped origin"
        );
        assert_eq!(
            send_same_origin_login(
                auth.clone(),
                binding,
                (
                    peer,
                    "[fe80::1234%252]:43210",
                    "http://[fe80::1234%255]:43210"
                ),
            )
            .await?,
            StatusCode::UNPROCESSABLE_ENTITY,
            "binding_host={binding_host} cross-zone link-local origin"
        );
        assert_eq!(
            send_same_origin_login(
                auth.clone(),
                binding,
                (peer, "[fe80::1234]:43210", "http://[fe80::9999%252]:43210"),
            )
            .await?,
            StatusCode::FORBIDDEN,
            "binding_host={binding_host} mismatched link-local IP origin"
        );
    }
    Ok(())
}
