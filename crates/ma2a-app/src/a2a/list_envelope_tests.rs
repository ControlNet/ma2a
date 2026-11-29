//! `ListTasks` JSON-RPC envelope and echoed request id byte budget tests.

use ma2a_core::service::AgentId;
use serde_json::{Value, json};

use super::{LocalStandIn, TestResult};
use crate::a2a::{
    backend::{Backend, Route},
    list::{MAX_RESPONSE_BYTES, list_with_budget},
    methods, rpc,
    view::Served,
};

#[tokio::test]
async fn listing_budget_includes_json_rpc_envelope_and_echoed_id() -> TestResult {
    // Given: three tasks where a page of two (`pageSize: 2`, so `nextPageToken` is non-empty)
    // fits a tight budget as a bare `ListTasks` result, but wrapping it in the JSON-RPC
    // success envelope with the request id exceeds that budget.
    let daemon = LocalStandIn::start(3, 400)?;
    let backend = Backend {
        state_dir: daemon.state_dir.clone(),
        paths: daemon.paths.clone(),
    };
    let route = Route::Local(AgentId::new("worker")?);
    let served = Served {
        backend: &backend,
        route: &route,
        base: "http://127.0.0.1",
    };
    let params = json!({"historyLength": 10, "pageSize": 2});
    let id = json!(1);
    let full = list_with_budget(served, &params, (&id, 10_000))
        .await
        .map_err(|error| error.message)?;
    let result_bytes = serde_json::to_vec(&full)?.len();
    let wrapped_bytes = serde_json::to_vec(&crate::a2a::rpc::success(&id, &full))?.len();
    assert!(wrapped_bytes > result_bytes);

    // When: budgeting exactly at `result_bytes` (smaller than the full JSON-RPC response).
    let page = list_with_budget(served, &params, (&id, result_bytes))
        .await
        .map_err(|error| error.message)?;
    let response_bytes = serde_json::to_vec(&crate::a2a::rpc::success(&id, &page))?.len();

    // Then: only one task fits so the serialized JSON-RPC response stays within budget.
    assert_eq!(
        page.get("tasks").and_then(Value::as_array).map(Vec::len),
        Some(1),
        "page should hold 1 task so JSON-RPC envelope fits within {result_bytes} bytes"
    );
    assert!(
        response_bytes <= result_bytes,
        "JSON-RPC response {response_bytes} exceeded budget {result_bytes}"
    );

    // A large echoed request id also counts against the budget so two tasks split across pages.
    let big_id = json!("r".repeat(1_500));
    let big_page = list_with_budget(served, &params, (&big_id, wrapped_bytes))
        .await
        .map_err(|error| error.message)?;
    let big_response_bytes =
        serde_json::to_vec(&crate::a2a::rpc::success(&big_id, &big_page))?.len();
    assert_eq!(
        big_page
            .get("tasks")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1),
        "page should hold 1 task when echoed id consumes budget"
    );
    assert!(
        big_response_bytes <= wrapped_bytes,
        "JSON-RPC response with big id ({big_response_bytes}) exceeded budget {wrapped_bytes}"
    );
    Ok(())
}

#[tokio::test]
async fn methods_call_forwards_request_id_to_list_tasks_budget() -> TestResult {
    // Given: 30 tasks (~36.6 KiB each) where 28 tasks fit in 1 MiB with a small id,
    // but a 40 KiB echoed request id pushes 28 tasks past MAX_RESPONSE_BYTES.
    let daemon = LocalStandIn::start(30, 12_000)?;
    let backend = Backend {
        state_dir: daemon.state_dir.clone(),
        paths: daemon.paths.clone(),
    };
    let route = Route::Local(AgentId::new("worker")?);
    let served = Served {
        backend: &backend,
        route: &route,
        base: "http://127.0.0.1",
    };
    let params = json!({"historyLength": 10, "pageSize": 30});
    let small_id = json!(1);
    let big_id = json!("r".repeat(40_000));

    // When: dispatching ListTasks through methods::call with a small and a large request id.
    let small_page = methods::call(
        served,
        &rpc::Request {
            id: small_id.clone(),
            method: "ListTasks".to_owned(),
            params: params.clone(),
        },
    )
    .await
    .map_err(|error| error.message)?;
    let big_page = methods::call(
        served,
        &rpc::Request {
            id: big_id.clone(),
            method: "ListTasks".to_owned(),
            params,
        },
    )
    .await
    .map_err(|error| error.message)?;

    // Then: the large echoed id reduces the page size so the JSON-RPC response stays within 1 MiB.
    let small_count = small_page
        .get("tasks")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or_default();
    let big_count = big_page
        .get("tasks")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or_default();
    let big_response_bytes = serde_json::to_vec(&rpc::success(&big_id, &big_page))?.len();
    assert!(
        big_response_bytes <= MAX_RESPONSE_BYTES,
        "methods::call ListTasks response ({big_response_bytes}) exceeded {MAX_RESPONSE_BYTES}"
    );
    assert!(
        big_count < small_count,
        "expected large id to fit fewer tasks than small id ({big_count} vs {small_count})"
    );
    Ok(())
}
