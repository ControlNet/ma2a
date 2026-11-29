//! Dual-stack loopback binding coverage.

#[path = "support/web.rs"]
mod support;

use ma2a_runtime::web::{WebAuthConfig, WebAuthService, WebServerConfig};
use ma2a_store::StoreConfig;
use support::{RunningServer, TempState, TestResult, clock};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipv6_loopback_uses_the_same_selected_port() -> TestResult {
    // Given
    let state = TempState::new("ipv6")?;
    let auth = WebAuthService::open(
        StoreConfig::new(state.path()),
        clock(5_000),
        WebAuthConfig::default(),
    )
    .await?;
    let server = RunningServer::start(auth, WebServerConfig::default()).await?;

    // When
    let mut stream =
        tokio::net::TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, server.port())).await?;
    stream
        .write_all(
            format!(
                "GET /api/v1/web/auth/state HTTP/1.1\r\nHost: [::1]:{}\r\nConnection: close\r\n\r\n",
                server.port()
            )
            .as_bytes(),
        )
        .await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;

    // Then
    assert!(response.starts_with(b"HTTP/1.1 200"));
    server.stop().await
}

#[test]
fn ui_start_refuses_scoped_ipv6_hosts_with_invalid_input_and_remediation() -> TestResult {
    for host in [
        "fe80::1%2",
        "fe80::1%eth0",
        "fe80::1%",
        "fe80::1%252",
        "[fe80::1%2]",
        "::1%2",
    ] {
        let request = serde_json::json!({
            "version": 1,
            "operation": "ui_start",
            "host": host,
            "port": 0,
        });
        let raw = serde_json::to_vec(&request)?;
        let error = ma2a_runtime::api::decode_command(&raw)
            .expect_err("scoped IPv6 host must be refused at parse");
        assert_eq!(
            error.code(),
            ma2a_core::ProtocolError::INVALID_INPUT,
            "{host}"
        );
        let remediation = error
            .remediation()
            .ok_or_else(|| format!("missing remediation for {host}"))?;
        assert!(
            remediation.contains("scoped") && remediation.contains("browser-reachable"),
            "{host}: {remediation}"
        );
        let rendered = error.to_string();
        assert!(
            rendered.contains("invalid_input") && rendered.contains(remediation),
            "{host}: {rendered}"
        );
        let encoded = ma2a_runtime::api::encode_error(error)?;
        let envelope: serde_json::Value = serde_json::from_slice(&encoded)?;
        assert_eq!(
            envelope.get("error").and_then(serde_json::Value::as_str),
            Some("invalid_input")
        );
        assert_eq!(
            envelope
                .get("remediation")
                .and_then(serde_json::Value::as_str),
            Some(remediation)
        );
    }
    Ok(())
}

#[cfg(any(target_os = "linux", windows))]
mod lifecycle_harness {
    use std::{net::SocketAddr, sync::Arc};

    use ma2a_runtime::{
        Runtime,
        api::decode_command,
        current_user::CurrentUserRuntime,
        ipc::{IpcPaths, LocalApiClient, LocalApiServer},
        web::{WebAssets, WebAuthConfig, WebLifecycle, WebRuntimeDependencies},
    };
    use ma2a_store::StoreConfig;
    use tokio_util::sync::CancellationToken;
    use zeroize::Zeroizing;

    use crate::support::{TempState, TestResult, clock};

    pub(super) struct UiHarness {
        _state: TempState,
        runtime: Runtime,
        web: WebLifecycle,
        client: LocalApiClient,
        cancellation: CancellationToken,
        api_task: tokio::task::JoinHandle<Result<(), ma2a_runtime::ipc::IpcError>>,
    }

    impl UiHarness {
        pub(super) async fn start(
            name: &str,
        ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
            let state = TempState::new(name)?;
            let runtime = Runtime::start(StoreConfig::new(state.path())).await?;
            let control = CurrentUserRuntime::open_at(
                state.path(),
                Arc::clone(&clock(6_000)) as Arc<dyn ma2a_runtime::web::Clock>,
                WebAuthConfig::default(),
            )
            .await?;
            control
                .web_auth()
                .change_password(
                    ma2a_runtime::web::PasswordAction::Set,
                    Zeroizing::new("web-binding-passphrase-9!".to_owned()),
                )
                .await?;
            let paths = IpcPaths::new(state.path())?;
            let client = LocalApiClient::new(paths.clone());
            let web = WebLifecycle::new(
                control.web_auth().clone(),
                WebRuntimeDependencies::new(
                    control.web_auth().clone(),
                    WebAssets::new(&[("index.html", b"ok")]),
                    client.clone(),
                ),
            );
            let api_server =
                LocalApiServer::bind_for_launch(paths, runtime.handle(), control, None)
                    .await?
                    .with_web_lifecycle(web.clone());
            let cancellation = CancellationToken::new();
            let child = cancellation.child_token();
            let api_task = tokio::spawn(async move {
                let _exit = api_server.serve(child).await?;
                Ok(())
            });
            Ok(Self {
                _state: state,
                runtime,
                web,
                client,
                cancellation,
                api_task,
            })
        }

        pub(super) async fn call(
            &self,
            payload: serde_json::Value,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            let raw = serde_json::to_vec(&payload)?;
            let bytes = self.client.call(&decode_command(&raw)?).await?;
            Ok(serde_json::from_slice(&bytes)?)
        }

        pub(super) fn parse_url(
            value: &serde_json::Value,
        ) -> Result<SocketAddr, Box<dyn std::error::Error + Send + Sync>> {
            let url = value
                .pointer("/result/payload/url")
                .and_then(serde_json::Value::as_str)
                .ok_or("missing ui_status url")?;
            Ok(url.trim_start_matches("http://").parse()?)
        }

        pub(super) async fn shutdown(self) -> TestResult {
            let _ = self.web.stop().await;
            self.cancellation.cancel();
            self.api_task.await??;
            self.runtime.shutdown().await?;
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mapped_wildcard_ui_start_restart_and_ipv6_loopback_isolation() -> TestResult {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    use lifecycle_harness::UiHarness;

    let harness = UiHarness::start("mapped-wildcard-lifecycle").await?;
    let first = UiHarness::parse_url(
        &harness
            .call(serde_json::json!({"version": 1, "operation": "ui_start", "host": "::ffff:0.0.0.0", "port": 0}))
            .await?,
    )?;
    let second = UiHarness::parse_url(
        &harness
            .call(serde_json::json!({"version": 1, "operation": "ui_start", "host": "127.0.0.1", "port": first.port()}))
            .await?,
    )?;
    assert_eq!(
        second,
        SocketAddr::from((Ipv4Addr::LOCALHOST, first.port()))
    );

    let mapped = UiHarness::parse_url(
        &harness
            .call(serde_json::json!({"version": 1, "operation": "ui_start", "host": "::ffff:0.0.0.0", "port": 0}))
            .await?,
    )?;
    let occupied_v6 = std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, mapped.port()))?;
    let conflict = harness
        .call(serde_json::json!({"version": 1, "operation": "ui_start", "host": "::1", "port": mapped.port()}))
        .await?;
    assert_eq!(
        conflict.get("error").and_then(serde_json::Value::as_str),
        Some("unavailable")
    );
    let status = UiHarness::parse_url(
        &harness
            .call(serde_json::json!({"version": 1, "operation": "ui_status"}))
            .await?,
    )?;
    assert_eq!(status, mapped);
    drop(tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, mapped.port())).await?);

    drop(occupied_v6);
    harness.shutdown().await
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipv6_wildcard_dual_stack_same_port_ui_restarts_cleanly() -> TestResult {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    use lifecycle_harness::UiHarness;

    let harness = UiHarness::start("ipv6-wildcard-dual-stack").await?;
    let wildcard = UiHarness::parse_url(
        &harness
            .call(
                serde_json::json!({"version": 1, "operation": "ui_start", "host": "::", "port": 0}),
            )
            .await?,
    )?;
    assert_eq!(wildcard.ip(), std::net::IpAddr::V6(Ipv6Addr::UNSPECIFIED));
    if std::fs::read_to_string("/proc/sys/net/ipv6/bindv6only")
        .is_ok_and(|value| value.trim() == "0")
    {
        assert_eq!(
            std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, wildcard.port()))
                .expect_err("dual-stack [::] must occupy same-port IPv4")
                .kind(),
            std::io::ErrorKind::AddrInUse
        );
    }

    let v4 = UiHarness::parse_url(
        &harness
            .call(serde_json::json!({"version": 1, "operation": "ui_start", "host": "127.0.0.1", "port": wildcard.port()}))
            .await?,
    )?;
    assert_eq!(v4, SocketAddr::from((Ipv4Addr::LOCALHOST, wildcard.port())));

    let v6_again = UiHarness::parse_url(
        &harness
            .call(serde_json::json!({"version": 1, "operation": "ui_start", "host": "::", "port": wildcard.port()}))
            .await?,
    )?;
    assert_eq!(v6_again, wildcard);
    harness.shutdown().await
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipv6_wildcard_to_occupied_ipv4_loopback_keeps_old_ui_online() -> TestResult {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    use lifecycle_harness::UiHarness;

    let harness = UiHarness::start("ipv6-wildcard-v4-occupied").await?;
    let wildcard = UiHarness::parse_url(
        &harness
            .call(
                serde_json::json!({"version": 1, "operation": "ui_start", "host": "::", "port": 0}),
            )
            .await?,
    )?;
    assert_eq!(wildcard.ip(), std::net::IpAddr::V6(Ipv6Addr::UNSPECIFIED));

    let occupied_v4 = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, wildcard.port()))?;
    let failed = harness
        .call(serde_json::json!({"version": 1, "operation": "ui_start", "host": "127.0.0.1", "port": wildcard.port()}))
        .await?;
    assert_eq!(
        failed.get("error").and_then(serde_json::Value::as_str),
        Some("unavailable")
    );
    let status = UiHarness::parse_url(
        &harness
            .call(serde_json::json!({"version": 1, "operation": "ui_status"}))
            .await?,
    )?;
    assert_eq!(status, wildcard);
    drop(tokio::net::TcpStream::connect((Ipv6Addr::LOCALHOST, wildcard.port())).await?);

    drop(occupied_v4);
    let v4 = UiHarness::parse_url(
        &harness
            .call(serde_json::json!({"version": 1, "operation": "ui_start", "host": "127.0.0.1", "port": wildcard.port()}))
            .await?,
    )?;
    assert_eq!(v4, SocketAddr::from((Ipv4Addr::LOCALHOST, wildcard.port())));

    let occupied_v6 = std::net::TcpListener::bind(wildcard)?;
    let failed_v6 = harness
        .call(serde_json::json!({"version": 1, "operation": "ui_start", "host": "::", "port": wildcard.port()}))
        .await?;
    assert_eq!(
        failed_v6.get("error").and_then(serde_json::Value::as_str),
        Some("unavailable")
    );
    let status_v4 = UiHarness::parse_url(
        &harness
            .call(serde_json::json!({"version": 1, "operation": "ui_status"}))
            .await?,
    )?;
    assert_eq!(status_v4, v4);
    drop(tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, wildcard.port())).await?);

    drop(occupied_v6);
    let v6_again = UiHarness::parse_url(
        &harness
            .call(serde_json::json!({"version": 1, "operation": "ui_start", "host": "::", "port": wildcard.port()}))
            .await?,
    )?;
    assert_eq!(v6_again, wildcard);
    harness.shutdown().await
}
