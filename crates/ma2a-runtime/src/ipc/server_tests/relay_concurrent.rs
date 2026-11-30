use std::{sync::Arc, time::Duration};

use ma2a_store::{Repository, StoreConfig};
use serde_json::{Value, json};
use tokio::{sync::Barrier, time::timeout};

use super::{
    super::{TestResult, no_effect_refusals::Served},
    call_json, private_configure_request, write_tls_files,
};
use crate::api;

const PROMPT: Duration = Duration::from_secs(15);

fn public_configure_request(request_id: &str, url: &str) -> Value {
    json!({
        "version": 1,
        "operation": "public_relay_configure",
        "request_id": request_id,
        "url": url,
    })
}

fn disable_request(operation: &str, request_id: &str) -> Value {
    json!({
        "version": 1,
        "operation": operation,
        "request_id": request_id,
    })
}

async fn run_pair(
    client: &crate::ipc::LocalApiClient,
    req_a: Value,
    req_b: Value,
) -> TestResult<(Value, Value)> {
    let barrier = Arc::new(Barrier::new(2));
    let spawn_one = |req: Value| {
        let client = client.clone();
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            barrier.wait().await;
            let command = api::decode_command(&serde_json::to_vec(&req)?)?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(serde_json::from_slice::<Value>(
                &client.call(&command).await?,
            )?)
        })
    };
    let (t1, t2) = (spawn_one(req_a), spawn_one(req_b));
    let (r1, r2) = (timeout(PROMPT, t1).await???, timeout(PROMPT, t2).await???);
    assert_eq!(r1.get("error"), None, "{r1}");
    assert_eq!(r2.get("error"), None, "{r2}");
    Ok((r1, r2))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_private_and_public_relay_configure_and_disable_preserve_both_edits()
-> TestResult {
    let served = Served::start().await?;
    let config = StoreConfig::new(&served.state.0);
    let space = served
        .runtime
        .handle()
        .create_owned_space("relay-concurrent".to_owned())
        .await?;
    let space_hex = api::encode_hex(space.as_bytes());
    let (cert_path, key_path) = write_tls_files(&served.state.0)?;

    let private_req = private_configure_request(
        (&"a1".repeat(16), "127.0.0.1:0", &space_hex),
        (&cert_path, &key_path),
    )?;
    let public_req =
        public_configure_request(&"a2".repeat(16), "https://fallback-1.example.invalid");
    run_pair(&served.client, private_req, public_req).await?;
    let stored = Repository::open(&config)?.relay_configuration()?;
    assert!(stored.private_provider_enabled);
    assert_eq!(stored.served_spaces, vec![space]);
    assert!(stored.public_fallback_enabled);
    assert_eq!(
        stored.public_relay_urls,
        vec!["https://fallback-1.example.invalid".to_owned()]
    );

    run_pair(
        &served.client,
        disable_request("private_relay_disable", &"a3".repeat(16)),
        public_configure_request(&"a4".repeat(16), "https://fallback-2.example.invalid"),
    )
    .await?;
    let stored = Repository::open(&config)?.relay_configuration()?;
    assert!(!stored.private_provider_enabled);
    assert!(stored.listener_address.is_none());
    assert!(stored.served_spaces.is_empty());
    assert!(stored.public_fallback_enabled);
    assert_eq!(
        stored.public_relay_urls,
        vec!["https://fallback-2.example.invalid".to_owned()]
    );

    let private_req = private_configure_request(
        (&"a6".repeat(16), "127.0.0.1:0", &space_hex),
        (&cert_path, &key_path),
    )?;
    run_pair(
        &served.client,
        disable_request("public_relay_disable", &"a5".repeat(16)),
        private_req,
    )
    .await?;
    let stored = Repository::open(&config)?.relay_configuration()?;
    assert!(!stored.public_fallback_enabled);
    assert!(stored.public_relay_urls.is_empty());
    assert!(stored.private_provider_enabled);
    assert_eq!(stored.served_spaces, vec![space]);

    let pub_status = call_json(
        &served,
        &json!({"version": 1, "operation": "public_relay_status"}),
    )
    .await?;
    assert_eq!(
        pub_status.pointer("/result/payload/configured"),
        Some(&json!(false))
    );
    served.stop().await
}
