//! SSE consumers distinguish heartbeat frames from revisioned state events.
use axum::body::Bytes;
use tokio_stream::{Stream, StreamExt as _};

type TestResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn is_heartbeat(frame: &str) -> bool {
    let mut non_empty = frame
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with(':'));
    match (non_empty.next(), non_empty.next(), non_empty.next()) {
        (None, _, _) => true,
        (Some("event: heartbeat"), Some(data), None) if data.starts_with("data:") => true,
        _ => false,
    }
}

pub(super) async fn next_state_event<S, E>(events: &mut S) -> TestResult<Option<String>>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::error::Error + Send + Sync + 'static,
{
    loop {
        let Some(frame) = events.next().await else {
            return Ok(None);
        };
        let frame = frame?;
        let event = std::str::from_utf8(&frame)?;
        if !is_heartbeat(event) {
            return Ok(Some(event.to_owned()));
        }
    }
}

#[tokio::test]
async fn heartbeat_before_state_event_does_not_replace_the_revision_notification() -> TestResult<()>
{
    let state = "data: {\"type\":\"snapshot_invalidated\",\"revision\":7}\n\n";
    let mut events = tokio_stream::iter([
        Ok::<_, std::io::Error>(Bytes::from_static(b":\n\n")),
        Ok(Bytes::from_static(b"event: heartbeat\ndata: {}\n\n")),
        Ok(Bytes::from_static(state.as_bytes())),
    ]);
    assert_eq!(next_state_event(&mut events).await?.as_deref(), Some(state));
    Ok(())
}

#[tokio::test]
async fn heartbeat_before_eof_is_not_a_state_event() -> TestResult<()> {
    // Test-only SSE fixture: a queued heartbeat may precede producer shutdown.
    let mut events = tokio_stream::iter([
        Ok::<_, std::io::Error>(Bytes::from_static(b":\n\n")),
        Ok(Bytes::from_static(b"event: heartbeat\ndata: {}\n\n")),
    ]);
    assert!(next_state_event(&mut events).await?.is_none());
    Ok(())
}
