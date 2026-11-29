use std::time::Duration;

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use tokio_stream::StreamExt as _;
use tower::ServiceExt as _;

use super::{HEARTBEAT_INTERVAL, POLL_INTERVAL};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn fetch_baseline(router: &axum::Router, cookie: &str) -> TestResult<(u64, u64, String)> {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/snapshot")
                .header("host", "127.0.0.1:43212")
                .header("cookie", cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let boot_id = response
        .headers()
        .get("x-ma2a-runtime-boot-id")
        .ok_or("missing boot id header")?
        .to_str()?
        .to_owned();
    let payload: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 65_536).await?)?;
    let revision = payload
        .get("revision")
        .and_then(serde_json::Value::as_u64)
        .ok_or("missing revision")?;
    let view_sequence = payload
        .get("view_sequence")
        .and_then(serde_json::Value::as_u64)
        .ok_or("missing view_sequence")?;
    Ok((revision, view_sequence, boot_id))
}

async fn next_paused_frame<S>(sse_body: &mut S, max_steps: usize) -> TestResult<Option<String>>
where
    S: tokio_stream::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin,
{
    for _ in 0..max_steps {
        tokio::time::advance(POLL_INTERVAL).await;
        for _ in 0..20 {
            tokio::select! {
                biased;
                maybe = sse_body.next() => {
                    return match maybe {
                        Some(Ok(chunk)) => Ok(Some(String::from_utf8(chunk.to_vec())?)),
                        Some(Err(error)) => Err(error.into()),
                        None => Ok(None),
                    };
                }
                () = tokio::task::yield_now() => {}
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    Err("timed out waiting for SSE frame under paused clock".into())
}

#[tokio::test(start_paused = true)]
async fn idle_stream_emits_named_heartbeat_events_after_authenticated_polls() -> TestResult {
    let (_state, runtime, cancel, task, paths, router, cookie) =
        super::tests::start_test_router().await?;
    let (revision, view_sequence, boot_id) = fetch_baseline(&router, &cookie).await?;

    let response = router
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/events?since={revision}&view_sequence={view_sequence}&boot_id={boot_id}"
                ))
                .header("host", "127.0.0.1:43212")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();

    let started = tokio::time::Instant::now();
    let first = next_paused_frame(&mut body, 20)
        .await?
        .ok_or("event stream closed before first heartbeat")?;
    assert!(
        started.elapsed() >= HEARTBEAT_INTERVAL,
        "heartbeat arrived too early: {:?}",
        started.elapsed()
    );
    assert_eq!(first, "event: heartbeat\ndata: {}\n\n");
    assert!(!first.contains("id:"));

    let after_first = tokio::time::Instant::now();
    let second = next_paused_frame(&mut body, 20)
        .await?
        .ok_or("event stream closed before second heartbeat")?;
    assert!(
        after_first.elapsed() >= HEARTBEAT_INTERVAL,
        "second heartbeat arrived too early: {:?}",
        after_first.elapsed()
    );
    assert_eq!(second, "event: heartbeat\ndata: {}\n\n");

    drop(body);
    cancel.cancel();
    task.await??;
    paths.remove_stale_endpoint()?;
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn revoked_session_closes_without_emitting_heartbeat() -> TestResult {
    let (_state, runtime, cancel, task, paths, router, cookie) =
        super::tests::start_test_router().await?;
    let (revision, view_sequence, boot_id) = fetch_baseline(&router, &cookie).await?;

    let response = router
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/events?since={revision}&view_sequence={view_sequence}&boot_id={boot_id}"
                ))
                .header("host", "127.0.0.1:43212")
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();

    let client = crate::ipc::LocalApiClient::new(paths.clone());
    let _revoked = client
        .call(&crate::api::Command::session_revoke_all()?)
        .await?;

    let next = next_paused_frame(&mut body, 20).await?;
    assert!(
        next.is_none(),
        "revoked stream must close without emitting any frame, got {next:?}"
    );

    cancel.cancel();
    task.await??;
    paths.remove_stale_endpoint()?;
    runtime.shutdown().await?;
    Ok(())
}
