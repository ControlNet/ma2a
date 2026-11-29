use axum::http::StatusCode;

use super::tests::{open_test_auth, send_guard_request_on_port};

#[tokio::test]
async fn host_guard_rejects_malformed_port_suffixes_on_port_80()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (_dir, auth) = open_test_auth().await?;
    let binding = Some(("127.0.0.1", "127.0.0.1:80"));
    let peer = "127.0.0.1:12345";

    for valid in ["127.0.0.1:80", "127.0.0.1"] {
        assert_eq!(
            send_guard_request_on_port(auth.clone(), (binding, 80), (peer, valid)).await?,
            StatusCode::OK,
            "valid host={valid}"
        );
    }
    for malformed in [
        "127.0.0.1:",
        "127.0.0.1:abc",
        "127.0.0.1:99999",
        "[::1]:abc",
        "127.0.0.1:8080",
    ] {
        assert_eq!(
            send_guard_request_on_port(auth.clone(), (binding, 80), (peer, malformed)).await?,
            StatusCode::FORBIDDEN,
            "malformed host={malformed}"
        );
    }
    Ok(())
}
