use ma2a_core::SpaceId;
use ma2a_store::StoreConfig;
use serde_json::{Value, json};

use super::{
    TempState, TestResult,
    support::{native_tls_config, write_tls_fixture},
    tick,
};
use crate::{Runtime, actor::relay_lifecycle_test::disabled_configuration};

fn control_round_count(snapshot: &Value) -> usize {
    snapshot
        .get("control_rounds")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

#[tokio::test(start_paused = true)]
async fn private_relay_running_convergence_advances_view_sequence_at_equal_revision() -> TestResult
{
    let state = TempState::new("relay-view-sequence")?;
    let transport = write_tls_fixture(&state)?;
    let runtime = Runtime::start(StoreConfig::new(&state.0)).await?;
    let handle = runtime.handle();
    // Wait for the startup control round to finish before taking baseline counts.
    handle.sync_control().await?;

    let unjoined_space = SpaceId::derive(b"unjoined-private-relay-view-sequence");
    let occupied = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = occupied.local_addr()?;
    let desired = native_tls_config(unjoined_space, address, transport);
    let error = handle
        .set_relay_configuration(desired)
        .await
        .expect_err("occupied listener must defer convergence");
    assert!(error.is_retryable_background());
    drop(occupied);

    let before_snapshot = handle.snapshot().await?;
    let before_value = before_snapshot.to_value();
    let before_stamp = handle.snapshot_stamp().await?.to_value();
    assert_eq!(
        before_value.pointer("/observed_relay_state/private_relay_provider_running"),
        Some(&json!(false))
    );
    let before_revision = before_snapshot.revision();
    let before_view = before_snapshot.view_sequence();
    let before_rounds = control_round_count(&before_value);
    assert_eq!(before_stamp.get("view_sequence"), Some(&json!(before_view)));

    tick(&handle).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while control_round_count(&handle.snapshot().await?.to_value()) <= before_rounds {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for periodic control round"
        );
        tokio::task::yield_now().await;
    }

    let after_snapshot = handle.snapshot().await?;
    let after_value = after_snapshot.to_value();
    let after_stamp = handle.snapshot_stamp().await?.to_value();
    assert_eq!(after_snapshot.revision(), before_revision);
    assert_eq!(
        after_value.pointer("/observed_relay_state/private_relay_provider_running"),
        Some(&json!(true))
    );
    assert!(
        after_snapshot.view_sequence() >= before_view + 2,
        "starting private relay did not advance view_sequence ({before_view} -> {})",
        after_snapshot.view_sequence()
    );
    assert_eq!(
        after_stamp.get("view_sequence"),
        Some(&json!(after_snapshot.view_sequence()))
    );

    // Stopping the running listener also advances view_sequence.
    let running_view = after_snapshot.view_sequence();
    handle
        .set_relay_configuration(disabled_configuration())
        .await?;
    let stopped_snapshot = handle.snapshot().await?;
    assert_eq!(
        stopped_snapshot
            .to_value()
            .pointer("/observed_relay_state/private_relay_provider_running"),
        Some(&json!(false))
    );
    assert!(
        stopped_snapshot.view_sequence() > running_view,
        "stopping private relay did not advance view_sequence ({running_view} -> {})",
        stopped_snapshot.view_sequence()
    );
    runtime.shutdown().await?;
    Ok(())
}
