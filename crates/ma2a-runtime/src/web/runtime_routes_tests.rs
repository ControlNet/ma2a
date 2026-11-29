use std::{convert::Infallible, fmt::Write as _};

use axum::{
    body::to_bytes,
    response::{IntoResponse as _, Sse, sse::Event},
};
use tokio::sync::mpsc;
use tokio_stream::{StreamExt as _, wrappers::ReceiverStream};

use super::*;

#[test]
fn snapshot_change_classifies_consecutive_gap_view_and_restart() {
    // Given
    let cursor = EventCursor {
        revision: 7,
        view_sequence: 3,
        boot_id: "00112233445566778899aabbccddeeff".to_owned(),
    };

    // When
    let unchanged = cursor.classify(&SnapshotStamp {
        revision: 7,
        view_sequence: 3,
        boot_id: cursor.boot_id.clone(),
    });
    let consecutive = cursor.classify(&SnapshotStamp {
        revision: 8,
        view_sequence: 3,
        boot_id: cursor.boot_id.clone(),
    });
    let view_step = cursor.classify(&SnapshotStamp {
        revision: 7,
        view_sequence: 4,
        boot_id: cursor.boot_id.clone(),
    });
    let view_jump = cursor.classify(&SnapshotStamp {
        revision: 7,
        view_sequence: 6,
        boot_id: cursor.boot_id.clone(),
    });
    let view_rollback = cursor.classify(&SnapshotStamp {
        revision: 7,
        view_sequence: 2,
        boot_id: cursor.boot_id.clone(),
    });
    let gap = cursor.classify(&SnapshotStamp {
        revision: 9,
        view_sequence: 3,
        boot_id: cursor.boot_id.clone(),
    });
    let restart = cursor.classify(&SnapshotStamp {
        revision: 8,
        view_sequence: 0,
        boot_id: "ffeeddccbbaa99887766554433221100".to_owned(),
    });

    // Then
    assert_eq!(unchanged, SnapshotChange::Unchanged);
    assert_eq!(consecutive, SnapshotChange::Consecutive);
    assert_eq!(view_step, SnapshotChange::Consecutive);
    assert_eq!(view_jump, SnapshotChange::Consecutive);
    assert_eq!(view_rollback, SnapshotChange::Resync);
    assert_eq!(gap, SnapshotChange::Resync);
    assert_eq!(restart, SnapshotChange::Resync);
}

#[tokio::test]
async fn queue_overflow_reserves_terminal_resync_event() {
    // Given
    let boot_id = "00112233445566778899aabbccddeeff".to_owned();
    let mut cursor = EventCursor {
        revision: 10,
        view_sequence: 0,
        boot_id: boot_id.clone(),
    };
    let (sender, receiver) = mpsc::channel(EVENT_CHANNEL_CAPACITY);

    // When
    for revision in 11..=18 {
        assert!(cursor.emit(
            &sender,
            &SnapshotStamp {
                revision,
                view_sequence: 0,
                boot_id: boot_id.clone(),
            }
        ));
    }
    let remains_open = cursor.emit(
        &sender,
        &SnapshotStamp {
            revision: 19,
            view_sequence: 0,
            boot_id,
        },
    );
    drop(sender);
    let response = Sse::new(ReceiverStream::new(receiver)).into_response();
    let events = to_bytes(response.into_body(), 16_384).await;
    assert!(events.is_ok(), "overflow event stream must serialize");
    let events = events.unwrap_or_default();
    let mut expected = String::new();
    for revision in 11..=18 {
        assert!(
            write!(
                &mut expected,
                "id: {revision}\ndata: {{\"changed\":{{}},\"revision\":{revision},\"type\":\"snapshot_invalidated\"}}\n\n"
            )
            .is_ok()
        );
    }
    expected.push_str("event: resync-required\ndata: {\"revision\":19}\n\n");

    // Then
    assert!(!remains_open);
    assert_eq!(events.as_ref(), expected.as_bytes());
}

#[tokio::test(start_paused = true)]
async fn heartbeat_is_an_unrevisioned_named_sse_event_and_does_not_pile_up() {
    // Given
    let (sender, receiver) = mpsc::channel::<Result<Event, Infallible>>(EVENT_CHANNEL_CAPACITY);
    let mut last_frame = tokio::time::Instant::now();
    let response = Sse::new(ReceiverStream::new(receiver)).into_response();
    let mut body = response.into_body().into_data_stream();

    // When: before the interval nothing is queued; at the interval one heartbeat is queued,
    // and further ticks do not pile up while that frame is still unread.
    tokio::time::advance(HEARTBEAT_INTERVAL - std::time::Duration::from_secs(1)).await;
    assert!(emit_heartbeat_if_due(&sender, &mut last_frame));
    assert_eq!(sender.capacity(), EVENT_CHANNEL_CAPACITY);

    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    assert!(emit_heartbeat_if_due(&sender, &mut last_frame));
    assert_eq!(sender.capacity(), EVENT_CHANNEL_CAPACITY - 1);

    tokio::time::advance(HEARTBEAT_INTERVAL).await;
    assert!(emit_heartbeat_if_due(&sender, &mut last_frame));
    assert_eq!(sender.capacity(), EVENT_CHANNEL_CAPACITY - 1);

    let frame = body.next().await;

    // Then
    let frame = frame.transpose();
    assert!(frame.is_ok(), "heartbeat body must serialize");
    assert_eq!(
        frame.unwrap_or(None),
        Some("event: heartbeat\ndata: {}\n\n".into())
    );
}

#[tokio::test(start_paused = true)]
async fn dropped_receiver_cancels_before_the_next_poll() {
    // Given
    let (sender, receiver) = mpsc::channel::<Result<Event, Infallible>>(1);
    drop(receiver);
    let mut interval = tokio::time::interval(POLL_INTERVAL);

    // When
    let open = wait_for_poll(&sender, &mut interval).await;

    // Then
    assert!(!open);
}
