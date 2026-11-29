//! Real QUIC streams with deterministic response loss, never random network failure.
use super::{BEFORE_EOF, classify_bootstrap_eof, exchange, exchange_replayable};
use crate::ENROLLMENT_ALPN;
use iroh::{
    Endpoint, RelayMode,
    endpoint::{Connection, ReadExactError, presets},
    protocol::{AcceptError, ProtocolHandler, Router},
};
use std::{
    future::pending,
    io,
    sync::{Arc, Mutex},
};
use tokio::{
    sync::Notify,
    time::{Duration, timeout},
};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Copy, Debug)]
enum FirstResponse {
    AlwaysLost,
    Lost,
    ResetBeforeEof,
    TrailingBytes,
    Invalid,
    Denied,
    Busy,
    LostThenBusy,
    LostThenExpired,
}

#[derive(Clone, Debug)]
struct ResponseLoss {
    first: FirstResponse,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
    before_eof: Arc<Notify>,
}

impl ProtocolHandler for ResponseLoss {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let answered = self.requests.lock().expect("request mutex").len();
        if matches!(self.first, FirstResponse::Busy)
            || (answered == 1 && matches!(self.first, FirstResponse::LostThenBusy))
        {
            connection.close(crate::inbound::BUSY_CLOSE_CODE.into(), b"");
            return Ok(());
        }
        let (mut send, mut receive) = connection.accept_bi().await?;
        let request = receive.read_to_end(4096).await.map_err(io::Error::other)?;
        let attempt = {
            let mut requests = self.requests.lock().expect("request mutex");
            requests.push(request);
            requests.len()
        };
        if matches!(self.first, FirstResponse::AlwaysLost)
            || (attempt == 1
                && matches!(
                    self.first,
                    FirstResponse::Lost
                        | FirstResponse::LostThenBusy
                        | FirstResponse::LostThenExpired
                ))
        {
            connection.close(1_u8.into(), b"test response loss");
            return Ok(());
        }
        // Test-only framing fixtures: Core signed-bootstrap validation is a
        // separate layer. Success contains one single-byte transport frame.
        let bytes: &[u8] = match self.first {
            FirstResponse::Lost
            | FirstResponse::AlwaysLost
            | FirstResponse::ResetBeforeEof
            | FirstResponse::Busy
            | FirstResponse::LostThenBusy => &[0, 0, 1, 0, 0, 0, 1, 42],
            FirstResponse::TrailingBytes => &[0, 0, 1, 0, 0, 0, 1, 42, 99],
            FirstResponse::Invalid => &[0, 0, 0],
            FirstResponse::Denied => &[1, 0, 0],
            FirstResponse::LostThenExpired => &[2, 0, 0],
        };
        send.write_all(bytes).await.map_err(io::Error::other)?;
        if attempt == 1 && matches!(self.first, FirstResponse::ResetBeforeEof) {
            self.before_eof.notified().await;
            send.reset(1_u8.into()).map_err(io::Error::other)?;
        } else {
            send.finish().map_err(io::Error::other)?;
        }
        connection.closed().await;
        Ok(())
    }
}

async fn scenario(first: FirstResponse, replayable: bool) -> TestResult {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let before_eof = Arc::new(Notify::new());
    let server = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_address_lookup()
        .alpns(vec![ENROLLMENT_ALPN.to_vec()])
        .bind()
        .await?;
    let address = server.addr();
    let router = Router::builder(server)
        .accept(
            ENROLLMENT_ALPN,
            ResponseLoss {
                first,
                requests: Arc::clone(&requests),
                before_eof: Arc::clone(&before_eof),
            },
        )
        .spawn();
    let client = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_address_lookup()
        .bind()
        .await?;
    let request = b"test exact redemption bytes";
    let result = BEFORE_EOF
        .scope(before_eof, async {
            if replayable {
                exchange_replayable(&client, address, request).await
            } else {
                exchange(&client, address, request).await
            }
        })
        .await;
    client.close().await;
    router.shutdown().await?;
    let requests = requests.lock().expect("request mutex");
    match first {
        FirstResponse::Lost | FirstResponse::ResetBeforeEof if replayable => {
            assert_eq!(result?, (0, vec![vec![42]]));
            assert_eq!(requests.len(), 2);
        }
        FirstResponse::AlwaysLost => {
            assert!(result.is_err());
            assert_eq!(requests.len(), 2);
        }
        FirstResponse::Lost | FirstResponse::ResetBeforeEof | FirstResponse::Invalid => {
            assert!(result.is_err());
            assert_eq!(requests.len(), 1);
        }
        FirstResponse::TrailingBytes => {
            assert!(result.is_err_and(|error| !error.is_lost_enrollment_response()));
            assert_eq!(requests.len(), 1);
        }
        FirstResponse::Denied => {
            assert_eq!(result?, (1, vec![]));
            assert_eq!(requests.len(), 1);
        }
        FirstResponse::Busy => {
            assert!(result.is_err_and(|error| error.is_enrollment_busy()));
            assert!(requests.is_empty());
        }
        // The first request may have taken effect, so a busy retry keeps the outcome unknown.
        FirstResponse::LostThenBusy => {
            assert!(result.is_err_and(|error| error.is_lost_enrollment_response()));
            assert_eq!(requests.len(), 1);
        }
        // A retry that sees Expired cannot prove the lost first attempt did not commit.
        FirstResponse::LostThenExpired => {
            assert!(result.is_err_and(|error| error.is_lost_enrollment_response()));
            assert_eq!(requests.len(), 2);
        }
    }
    assert!(requests.iter().all(|bytes| bytes == request));
    drop(requests);
    Ok(())
}

#[tokio::test]
async fn lost_redemption_response_retries_identical_bytes_once() -> TestResult {
    scenario(FirstResponse::Lost, true).await
}
#[tokio::test]
async fn ordinary_enrollment_exchange_does_not_retry_ambiguous_effects() -> TestResult {
    scenario(FirstResponse::Lost, false).await
}
#[tokio::test]
async fn malformed_bootstrap_is_not_retried() -> TestResult {
    scenario(FirstResponse::Invalid, true).await
}
#[tokio::test]
async fn explicit_enrollment_denial_is_not_retried() -> TestResult {
    scenario(FirstResponse::Denied, true).await
}

#[tokio::test]
async fn repeated_response_loss_stops_after_one_retry() -> TestResult {
    scenario(FirstResponse::AlwaysLost, true).await
}

#[tokio::test]
async fn a_busy_owner_is_reported_as_busy_without_a_retry() -> TestResult {
    scenario(FirstResponse::Busy, true).await
}

#[tokio::test]
async fn a_busy_retry_after_a_lost_answer_stays_unknown() -> TestResult {
    scenario(FirstResponse::LostThenBusy, true).await
}

#[tokio::test]
async fn an_expired_retry_after_a_lost_answer_stays_unknown() -> TestResult {
    scenario(FirstResponse::LostThenExpired, true).await
}

#[tokio::test]
async fn reset_before_bootstrap_eof_retries_identical_bytes_once() -> TestResult {
    scenario(FirstResponse::ResetBeforeEof, true).await
}

#[tokio::test]
async fn trailing_bytes_after_bootstrap_are_not_retried() -> TestResult {
    scenario(FirstResponse::TrailingBytes, true).await
}

#[tokio::test(start_paused = true)]
async fn timeout_waiting_for_bootstrap_eof_is_classified_as_lost_response() {
    let elapsed = timeout(
        Duration::from_secs(1),
        pending::<Result<(), ReadExactError>>(),
    )
    .await;
    let error = classify_bootstrap_eof(&elapsed).expect_err("timeout must fail");
    assert!(error.is_lost_enrollment_response());
}
