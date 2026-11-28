//! Task views: bounded history reads and zero-history behavior.

use serde_json::json;

use ma2a_core::service::AgentId;
use ma2a_runtime::ipc::IpcPaths;

use super::{
    Served, of,
    scan::{EventScan, WaitingPrompt, add_page},
};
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
    let mut scan = EventScan::new(None, None);
    let next = add_page(&mut scan, &page, (0, 2));
    let (history, _) = scan.finish("t", false);

    // Then
    assert_eq!(history.len(), 1);
    assert_eq!(next, None);
    let mut whole_scan = EventScan::new(None, None);
    assert_eq!(add_page(&mut whole_scan, &page, (0, 3)), Some(3));
    let (whole, _) = whole_scan.finish("t", false);
    assert_eq!(whole.len(), 2);
}

#[test]
fn bounded_scan_retains_at_most_history_limit_raw_messages() {
    let first = json!({"role": "agent", "parts": [{"kind": "text", "content": "q1"}]});
    let second = json!({"role": "user", "parts": [{"kind": "text", "content": "a1"}]});
    let page = json!({
        "events": [
            {"seq": 1, "kind": "message", "message": first, "message_elided": false},
            {"seq": 2, "kind": "message", "message": second, "message_elided": false},
        ],
        "more": false,
    });
    let mut scan = EventScan::new(Some(1), Some(&json!({"role": "user", "parts": []})));
    assert_eq!(scan.tail.len(), 1);
    add_page(&mut scan, &page, (0, 2));
    assert_eq!(scan.tail.len(), 1);
    let (history, prompt) = scan.finish("t", true);
    assert_eq!(history.len(), 1);
    assert_eq!(
        history
            .first()
            .and_then(|entry| entry.pointer("/parts/0/text")),
        Some(&json!("a1"))
    );
    assert!(matches!(
        prompt,
        WaitingPrompt::Message(ref value) if value.pointer("/parts/0/text") == Some(&json!("q1"))
    ));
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

#[test]
fn a_newer_agent_message_clears_an_earlier_elided_message() {
    let first = json!({"role": "agent", "parts": [{"kind": "text", "content": "q1"}]});
    let second = json!({"role": "agent", "parts": [{"kind": "text", "content": "q2"}]});
    let page = json!({
        "events": [
            {"seq": 1, "kind": "message", "message": first, "message_role": "agent", "message_elided": false},
            {"seq": 2, "kind": "message", "message": null, "message_role": "agent", "message_elided": true},
            {"seq": 3, "kind": "message", "message": second, "message_role": "agent", "message_elided": false},
        ],
        "more": false,
    });
    let mut scan = EventScan::new(None, None);
    assert_eq!(add_page(&mut scan, &page, (0, 3)), None);
    let (history, prompt) = scan.finish("t", true);
    assert_eq!(history.len(), 2);
    assert!(matches!(
        prompt,
        WaitingPrompt::Message(ref value) if value.pointer("/parts/0/text") == Some(&json!("q2"))
    ));
}

#[test]
fn an_elided_creator_message_does_not_clear_an_earlier_agent_prompt() {
    let question = json!({"role": "agent", "parts": [{"kind": "text", "content": "q1"}]});
    let page = json!({
        "events": [
            {"seq": 1, "kind": "message", "message": question, "message_role": "agent", "message_elided": false},
            {"seq": 2, "kind": "message", "message": null, "message_role": "user", "message_elided": true},
        ],
        "more": false,
    });
    let mut scan = EventScan::new(None, None);
    assert_eq!(add_page(&mut scan, &page, (0, 2)), None);
    let (_, prompt) = scan.finish("t", true);
    assert!(matches!(
        prompt,
        WaitingPrompt::Message(ref value) if value.pointer("/parts/0/text") == Some(&json!("q1"))
    ));
}
