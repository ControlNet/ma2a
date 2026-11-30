use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::{sync::Barrier, time::timeout};

use super::{Harness, TestResult, call, text};

const PROMPT: Duration = Duration::from_secs(15);

pub(super) fn root_req(
    (op, request_id): (&str, &str),
    (space, root): (&str, &str),
    local: Option<(&str, &str)>,
) -> Value {
    let (path, access) = match local {
        Some((path, access)) => (json!(path), json!(access)),
        None => (Value::Null, Value::Null),
    };
    let mut body = json!({
        "version": 1, "operation": op, "request_id": request_id, "space_id": space,
        "kind": "files_root", "root": root, "host": null, "port_start": null,
        "port_end": null, "agent": null, "service": null,
    });
    if op == "service_expose"
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("path".to_owned(), path);
        obj.insert("access".to_owned(), access);
    }
    body
}

pub(super) async fn list_exposures(client: &crate::ipc::LocalApiClient) -> TestResult<Vec<Value>> {
    let listed = call(
        client,
        json!({"version": 1, "operation": "service_exposure_list"}),
    )
    .await?;
    Ok(listed
        .pointer("/result/payload")
        .and_then(Value::as_array)
        .ok_or("exposures array missing")?
        .clone())
}

async fn run_expose_unexpose_round(harness: &Harness, dir_str: &str, round: u8) -> TestResult {
    let initially_present = round.is_multiple_of(2);
    if initially_present {
        let seed = call(
            &harness.client,
            root_req(
                ("service_expose", &format!("e0{round:02x}").repeat(8)),
                (&harness.space, "docs"),
                Some((dir_str, "read_only")),
            ),
        )
        .await?;
        assert_eq!(text(&seed, "/result/type"), Some("service_exposed"));
    }
    let barrier = Arc::new(Barrier::new(2));
    let t_expose = tokio::spawn({
        let client = harness.client.clone();
        let barrier = Arc::clone(&barrier);
        let req = root_req(
            ("service_expose", &format!("e1{round:02x}").repeat(8)),
            (&harness.space, "docs"),
            Some((dir_str, "read_write")),
        );
        async move {
            barrier.wait().await;
            call(&client, req).await
        }
    });
    let t_unexpose = tokio::spawn({
        let client = harness.client.clone();
        let req = root_req(
            ("service_unexpose", &format!("e2{round:02x}").repeat(8)),
            (&harness.space, "docs"),
            None,
        );
        async move {
            barrier.wait().await;
            call(&client, req).await
        }
    });
    let exposed = timeout(PROMPT, t_expose).await???;
    let unexposed = timeout(PROMPT, t_unexpose).await???;
    assert_eq!(text(&exposed, "/result/type"), Some("service_exposed"));

    let list = list_exposures(&harness.client).await?;
    if text(&unexposed, "/result/type") == Some("service_unexposed") {
        match text(&unexposed, "/result/payload/access") {
            Some("read_write") => assert!(list.is_empty(), "list={list:?}"),
            Some("read_only") => {
                assert!(initially_present);
                let first = list.first().ok_or("expected remaining exposure")?;
                assert_eq!(list.len(), 1);
                assert_eq!(text(first, "/access"), Some("read_write"));
            }
            other => return Err(format!("unexpected access: {other:?}").into()),
        }
    } else {
        assert!(!initially_present);
        assert_eq!(text(&unexposed, "/error"), Some("not_found"));
        let first = list.first().ok_or("expected remaining exposure")?;
        assert_eq!(list.len(), 1);
        assert_eq!(text(first, "/access"), Some("read_write"));
    }
    if !list.is_empty() {
        let cleanup = call(
            &harness.client,
            root_req(
                ("service_unexpose", &format!("e3{round:02x}").repeat(8)),
                (&harness.space, "docs"),
                None,
            ),
        )
        .await?;
        assert_eq!(text(&cleanup, "/result/type"), Some("service_unexposed"));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_expose_and_unexpose_of_same_name_leave_consistent_list() -> TestResult {
    let harness = Harness::start("services-expose-unexpose").await?;
    let dir = harness.state_dir().join("shared-root");
    std::fs::create_dir_all(&dir)?;
    let dir_str = dir.to_str().ok_or("dir path")?;

    for round in 0_u8..6 {
        run_expose_unexpose_round(&harness, dir_str, round).await?;
    }

    call(
        &harness.client,
        root_req(
            ("service_expose", &"e4".repeat(16)),
            (&harness.space, "docs"),
            Some((dir_str, "read_only")),
        ),
    )
    .await?;
    let barrier = Arc::new(Barrier::new(2));
    let mut unexposes = Vec::new();
    for tag in ["e5", "e6"] {
        let client = harness.client.clone();
        let barrier = Arc::clone(&barrier);
        let req = root_req(
            ("service_unexpose", &tag.repeat(16)),
            (&harness.space, "docs"),
            None,
        );
        unexposes.push(tokio::spawn(async move {
            barrier.wait().await;
            call(&client, req).await
        }));
    }
    let u1 = timeout(PROMPT, unexposes.remove(0)).await???;
    let u2 = timeout(PROMPT, unexposes.remove(0)).await???;
    assert_eq!(
        [text(&u1, "/result/type"), text(&u2, "/result/type")]
            .into_iter()
            .filter(|t| *t == Some("service_unexposed"))
            .count(),
        1
    );
    assert_eq!(
        [text(&u1, "/error"), text(&u2, "/error")]
            .into_iter()
            .filter(|e| *e == Some("not_found"))
            .count(),
        1
    );
    assert!(list_exposures(&harness.client).await?.is_empty());
    harness.stop().await
}
