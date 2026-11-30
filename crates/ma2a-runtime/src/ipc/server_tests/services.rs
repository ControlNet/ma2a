#[path = "services_caps_test.rs"]
mod caps;
#[path = "services_concurrent.rs"]
mod concurrent;

use serde_json::{Value, json};

use super::*;

pub(super) async fn call(client: &LocalApiClient, request: Value) -> TestResult<Value> {
    let command = api::decode_command(&serde_json::to_vec(&request)?)?;
    Ok(serde_json::from_slice(&client.call(&command).await?)?)
}

pub(super) fn text<'a>(response: &'a Value, pointer: &str) -> Option<&'a str> {
    response.pointer(pointer).and_then(Value::as_str)
}

fn root_exposure(request_id: &str, space: &str, path: &str) -> Value {
    json!({
        "version": 1, "operation": "service_expose", "request_id": request_id, "space_id": space,
        "kind": "files_root", "root": "docs", "path": path, "access": "read_only",
        "host": null, "port_start": null, "port_end": null, "agent": null, "service": null,
    })
}

pub(super) struct Harness {
    runtime: Runtime,
    live_server: LiveServer,
    pub(super) client: LocalApiClient,
    /// The connection slots ordinary local traffic competes for.
    pub(super) slots: Arc<tokio::sync::Semaphore>,
    space: String,
    local: String,
    state: TempState,
}

impl Harness {
    pub(super) async fn start(name: &str) -> TestResult<Self> {
        let state = TempState::new_named(name)?;
        let runtime = Runtime::start(StoreConfig::new(&state.0)).await?;
        let handle = runtime.handle();
        let space = api::encode_hex(
            handle
                .create_owned_space("svc".to_owned())
                .await?
                .as_bytes(),
        );
        let local = api::encode_hex(handle.status().await?.endpoint_id().as_bytes());
        let control = CurrentUserRuntime::open_at(
            &state.0,
            Arc::new(SystemClock::default()),
            WebAuthConfig::default(),
        )
        .await?;
        let paths = IpcPaths::new(&state.0)?;
        let server = LocalApiServer::bind_for_launch(paths.clone(), handle, control, None).await?;
        let slots = server.business_slots();
        Ok(Self {
            runtime,
            live_server: LiveServer::spawn(server),
            client: LocalApiClient::new(paths),
            slots,
            space,
            local,
            state,
        })
    }

    /// Borrows the Runtime's state directory.
    pub(super) fn state_dir(&self) -> &std::path::Path {
        &self.state.0
    }

    /// Borrows the Runtime's hosted services.
    pub(super) fn hosted(&self) -> TestResult<crate::hosting::HostedServices> {
        Ok(self
            .runtime
            .handle()
            .hosted()
            .ok_or("hosted services are not running")?
            .clone())
    }

    pub(super) async fn stop(self) -> TestResult {
        assert_eq!(self.live_server.cancel().await?, ServerExit::Cancelled);
        self.runtime.shutdown().await?;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exposures_are_canonical_bound_once_and_removed_exactly() -> TestResult {
    let harness = Harness::start("services-exposure").await?;
    let (client, space) = (&harness.client, harness.space.as_str());
    let exported = TempState::new_named("services-root")?;
    let other = TempState::new_named("services-other")?;
    let exported_path = exported.0.to_str().ok_or("path")?;

    let exposed = call(
        client,
        root_exposure("20202020202020202020202020202020", space, exported_path),
    )
    .await?;
    assert_eq!(text(&exposed, "/result/type"), Some("service_exposed"));
    let canonical = std::fs::canonicalize(&exported.0)?;
    assert_eq!(text(&exposed, "/result/payload/path"), canonical.to_str());
    let replayed = call(
        client,
        root_exposure("20202020202020202020202020202020", space, exported_path),
    )
    .await?;
    assert_eq!(replayed, exposed);
    let rebound = call(
        client,
        root_exposure(
            "21212121212121212121212121212121",
            space,
            other.0.to_str().ok_or("path")?,
        ),
    )
    .await?;
    assert_eq!(text(&rebound, "/error"), Some("conflict"));
    let relative = call(
        client,
        root_exposure("22222222222222222222222222222222", space, "docs"),
    )
    .await?;
    assert_eq!(text(&relative, "/error"), Some("invalid_input"));
    let proxy = call(client, json!({
        "version": 1, "operation": "service_expose", "request_id": "23232323232323232323232323232323",
        "space_id": space, "kind": "proxy", "root": null, "path": null, "access": null,
        "host": "*", "port_start": 8000, "port_end": 8080, "agent": null, "service": null,
    }))
    .await?;
    assert_eq!(text(&proxy, "/result/payload/host"), Some("*"));

    let listed = call(
        client,
        json!({"version": 1, "operation": "service_exposure_list"}),
    )
    .await?;
    let kinds = listed
        .pointer("/result/payload")
        .and_then(Value::as_array)
        .ok_or("exposures")?
        .iter()
        .filter_map(|exposure| exposure.get("kind").and_then(Value::as_str))
        .collect::<Vec<_>>();
    assert_eq!(kinds, ["files_root", "proxy"]);

    let unexpose = |request_id: &str| {
        json!({
            "version": 1, "operation": "service_unexpose", "request_id": request_id, "space_id": space,
            "kind": "files_root", "root": "docs", "host": null, "port_start": null, "port_end": null, "agent": null, "service": null,
        })
    };
    let removed = call(client, unexpose("24242424242424242424242424242424")).await?;
    assert_eq!(text(&removed, "/result/payload/path"), canonical.to_str());
    let missing = call(client, unexpose("25252525252525252525252525252525")).await?;
    assert_eq!(text(&missing, "/error"), Some("not_found"));
    harness.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grants_are_owner_signed_and_operations_start_empty() -> TestResult {
    let harness = Harness::start("services-grant").await?;
    let grant = |request_id: &str, peer: &str| {
        json!({
            "version": 1, "operation": "space_grant", "request_id": request_id,
            "space_id": harness.space, "peer_endpoint_id": peer, "files_read": true,
            "files_write": false, "exec": true, "shell": false, "proxy": false, "process": true, "agent": false, "service": false,
        })
    };
    let granted = call(
        &harness.client,
        grant("26262626262626262626262626262626", &harness.local),
    )
    .await?;
    assert_eq!(text(&granted, "/result/type"), Some("space_granted"));
    assert_eq!(
        granted.pointer("/result/payload/files_read"),
        Some(&json!(true))
    );
    assert_eq!(granted.pointer("/result/payload/exec"), Some(&json!(true)));
    assert_eq!(
        granted.pointer("/result/payload/process"),
        Some(&json!(true))
    );
    assert_eq!(granted.pointer("/result/payload/echo"), Some(&json!(true)));
    let unknown = call(
        &harness.client,
        grant("27272727272727272727272727272727", PEER_ENDPOINT_ID),
    )
    .await?;
    assert_eq!(text(&unknown, "/error"), Some("not_found"));

    let operations = call(
        &harness.client,
        json!({"version": 1, "operation": "operations_status"}),
    )
    .await?;
    assert_eq!(
        operations.pointer("/result/payload"),
        Some(&json!({"active_count": 0, "active": [], "recent_count": 0, "recent": []}))
    );
    harness.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_commands_answer_an_empty_host_and_process_exposure_round_trips() -> TestResult {
    let harness = Harness::start("services-process").await?;
    let (client, space) = (&harness.client, harness.space.as_str());
    let listed = call(
        client,
        json!({"version": 1, "operation": "process_list", "after": null}),
    )
    .await?;
    assert_eq!(text(&listed, "/result/type"), Some("processes"));
    assert_eq!(
        listed.pointer("/result/payload"),
        Some(&json!({"processes": [], "next": null}))
    );
    let missing = "0102030405060708090a0b0c0d0e0f10";
    let unknown = [
        json!({"version": 1, "operation": "process_inspect", "process_id": missing}),
        json!({
            "version": 1, "operation": "process_terminate",
            "request_id": "28282828282828282828282828282828", "process_id": missing, "grace_ms": 0,
        }),
        json!({
            "version": 1, "operation": "process_delete",
            "request_id": "29292929292929292929292929292929", "process_id": missing,
        }),
    ];
    for request in unknown {
        assert_eq!(
            text(&call(client, request).await?, "/error"),
            Some("not_found")
        );
    }

    let exposure = |operation: &str, request_id: &str| {
        json!({
            "version": 1, "operation": operation, "request_id": request_id, "space_id": space,
            "kind": "process", "root": null, "path": null, "access": null,
            "host": null, "port_start": null, "port_end": null, "agent": null, "service": null,
        })
    };
    let exposed = call(
        client,
        exposure("service_expose", "2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a"),
    )
    .await?;
    assert_eq!(text(&exposed, "/result/payload/kind"), Some("process"));
    let mut removal = exposure("service_unexpose", "2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b");
    removal.as_object_mut().ok_or("object")?.remove("path");
    removal.as_object_mut().ok_or("object")?.remove("access");
    let removed = call(client, removal).await?;
    assert_eq!(text(&removed, "/result/type"), Some("service_unexposed"));
    harness.stop().await
}
