//! Task views: bounded history reads and zero-history behavior.

use serde_json::json;

use ma2a_core::service::AgentId;
use ma2a_runtime::ipc::IpcPaths;

use super::{Served, add_page, of};
use crate::a2a::{
    backend::{Backend, Route},
    mapping::Detail,
};

#[test]
fn history_stops_at_the_last_event_the_details_counted() {
    // Given: a page holding a message the details did not count yet.
    let message = json!({"role": "agent", "parts": [{"text": "hi"}]});
    let page = json!({"events": [
        {"seq": 1, "message": message},
        {"seq": 2, "message": null},
        {"seq": 3, "message": message},
    ], "more": true});

    // When
    let mut history = Vec::new();
    let next = add_page(&mut history, &page, ("t", 0, 2));

    // Then
    assert_eq!(history.len(), 1);
    assert_eq!(next, None);
    let mut whole = Vec::new();
    assert_eq!(add_page(&mut whole, &page, ("t", 0, 3)), Some(3));
    assert_eq!(whole.len(), 2);
}

#[tokio::test]
async fn a_view_without_history_reads_no_events() -> Result<(), Box<dyn std::error::Error>> {
    // Given: a Runtime that is not running, so reading any event fails.
    let state_dir = std::env::temp_dir().join("ma2a-a2a-view-no-runtime");
    let backend = Backend {
        paths: IpcPaths::new(&state_dir)?,
        state_dir,
    };
    let route = Route::Local(AgentId::new("lead")?);
    let served = Served {
        backend: &backend,
        route: &route,
        base: "http://127.0.0.1",
    };
    let details = |state: &str| json!({"task": {"task_id": "t", "state": state, "last_seq": 4}});
    let none = Detail {
        history: Some(0),
        artifacts: true,
    };

    // Then: an ended task's view with no history needs no event.
    assert!(of(served, &details("completed"), none).await.is_ok());
    // A waiting task's status still shows the newest Agent message, read from its events.
    assert!(of(served, &details("waiting"), none).await.is_err());
    Ok(())
}
