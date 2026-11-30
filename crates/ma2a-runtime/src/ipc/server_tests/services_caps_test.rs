use std::{sync::Arc, time::Duration};

use ma2a_core::SpaceId;
use ma2a_core::service::{ProxyHostPattern, ProxyRule, RootAccess, RootName};
use ma2a_store::{FileRootExposure, LocalExposure, Repository, StoreConfig};
use serde_json::{Value, json};
use tokio::{sync::Barrier, time::timeout};

use super::concurrent::{list_exposures, root_req};
use super::{Harness, TestResult, call, text};

const PROMPT: Duration = Duration::from_secs(15);

fn parse_space_id(hex: &str) -> TestResult<SpaceId> {
    let bytes = hex
        .as_bytes()
        .chunks_exact(2)
        .map(|chunk| u8::from_str_radix(std::str::from_utf8(chunk)?, 16).map_err(Into::into))
        .collect::<TestResult<Vec<u8>>>()?;
    Ok(SpaceId::try_from(bytes.as_slice())?)
}

async fn run_cap_race(
    client: &crate::ipc::LocalApiClient,
    requests: Vec<Value>,
    expected_remediation: &str,
) -> TestResult<(usize, usize)> {
    let barrier = Arc::new(Barrier::new(requests.len()));
    let tasks: Vec<_> = requests
        .into_iter()
        .map(|req| {
            let client = client.clone();
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                barrier.wait().await;
                call(&client, req).await
            })
        })
        .collect();
    let (mut succeeded, mut refused) = (0_usize, 0_usize);
    for task in tasks {
        let reply = timeout(PROMPT, task).await???;
        if text(&reply, "/result/type") == Some("service_exposed") {
            succeeded += 1;
        } else {
            assert_eq!(text(&reply, "/error"), Some("invalid_input"), "{reply}");
            assert_eq!(
                text(&reply, "/remediation"),
                Some(expected_remediation),
                "{reply}"
            );
            refused += 1;
        }
    }
    Ok((succeeded, refused))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_service_expose_calls_respect_the_256_exposure_cap() -> TestResult {
    let harness = Harness::start("services-cap-256").await?;
    let space_id = parse_space_id(&harness.space)?;
    {
        let mut repo = Repository::open(&StoreConfig::new(harness.state_dir()))?;
        for port in 10_000_u16..10_250 {
            let rule = ProxyRule::new(ProxyHostPattern::Any, (port, port))?;
            repo.expose_service(space_id, &LocalExposure::Proxy(rule))?;
        }
    }
    let requests = (0_usize..10)
        .map(|idx| {
            let port = 11_000_u16 + u16::try_from(idx)?;
            Ok(json!({
                "version": 1, "operation": "service_expose",
                "request_id": format!("{:02x}", 0xb0 + idx).repeat(16),
                "space_id": harness.space, "kind": "proxy", "root": null, "path": null,
                "access": null, "host": "*", "port_start": port, "port_end": port,
                "agent": null, "service": null,
            }))
        })
        .collect::<TestResult<Vec<_>>>()?;

    let (succeeded, refused) = run_cap_race(
        &harness.client,
        requests,
        "at most 256 exposures; remove one first",
    )
    .await?;
    assert_eq!((succeeded, refused), (6, 4));
    assert_eq!(list_exposures(&harness.client).await?.len(), 256);
    harness.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_service_expose_calls_respect_the_response_byte_cap() -> TestResult {
    let harness = Harness::start("services-cap-bytes").await?;
    let space_id = parse_space_id(&harness.space)?;
    {
        let mut repo = Repository::open(&StoreConfig::new(harness.state_dir()))?;
        let long_dir = format!("/{}", "d".repeat(510));
        for idx in 0_usize..82 {
            let root = FileRootExposure::new(
                RootName::new(&format!("seed{idx:03}"))?,
                long_dir.clone(),
                RootAccess::ReadOnly,
            );
            repo.expose_service(space_id, &LocalExposure::FilesRoot(root))?;
        }
    }
    let total = 20_usize;
    let requests = (0..total)
        .map(|idx| {
            let dir = harness
                .state_dir()
                .join("a".repeat(90))
                .join(format!("{idx:02}-{}", "b".repeat(90)));
            std::fs::create_dir_all(&dir)?;
            let dir_str = dir.to_str().ok_or("dir path")?;
            Ok(root_req(
                ("service_expose", &format!("{:02x}", 0xc0 + idx).repeat(16)),
                (&harness.space, &format!("live{idx:02}")),
                Some((dir_str, "read_only")),
            ))
        })
        .collect::<TestResult<Vec<_>>>()?;

    let (succeeded, refused) = run_cap_race(
        &harness.client,
        requests,
        "the exposure list would exceed one response; remove an exposure or use a shorter path",
    )
    .await?;
    assert!(succeeded > 0 && succeeded < total, "succeeded={succeeded}");
    assert_eq!(refused, total - succeeded);
    assert_eq!(list_exposures(&harness.client).await?.len(), 82 + succeeded);
    harness.stop().await
}
