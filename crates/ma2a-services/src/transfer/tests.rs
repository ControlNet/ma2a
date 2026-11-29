//! Unit tests for Transfer download deadlines and blocking-worker permit accounting.

use std::{fs, sync::atomic::Ordering, time::Duration};

use ma2a_core::service::{
    FrameKind, RemotePath, ServiceError, TransferAccept, TransferRequest, TransferResource,
    TransferResult,
};

use super::{
    BLOCKING_JOBS, MAX_BLOCKING_JOBS,
    hooks::Stage,
    test_support::{
        TEST_LOCK, TempDir, TestResult, advance_past_stall, spawn_transfer, stall_hook,
        wait_all_permits_free,
    },
};
use crate::{reply::STALL_DEADLINE, report::OperationEnd};

#[tokio::test(start_paused = true)]
async fn a_stalled_open_rejects_after_the_stall_deadline_and_keeps_its_slot() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("stalled-open")?;
    fs::write(root.path().join("file"), b"hello")?;
    let stall = stall_hook(Stage::Open, root.path());
    let request = TransferRequest::Get(
        TransferResource::File(RemotePath::parse("docs:/file")?),
        0,
        None,
    );
    let ((mut reader, _writer), server) = spawn_transfer(root.path(), request)?;

    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);

    advance_past_stall(&server).await;

    assert_eq!(reader.expect().await?.rejection()?, ServiceError::TimedOut);
    assert_eq!(
        server.await?.end,
        OperationEnd::Rejected(ServiceError::TimedOut)
    );
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);

    stall.release_and_wait();
    wait_all_permits_free();
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_stalled_read_fails_after_the_stall_deadline_and_keeps_its_slot() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("stalled-read")?;
    fs::write(root.path().join("file"), b"hello")?;
    let stall = stall_hook(Stage::Read, root.path());
    let request = TransferRequest::Get(
        TransferResource::File(RemotePath::parse("docs:/file")?),
        0,
        None,
    );
    let ((mut reader, _writer), server) = spawn_transfer(root.path(), request)?;

    let accept = reader.expect().await?;
    assert!(matches!(
        TransferAccept::decode(accept.payload())?,
        TransferAccept::Get(_)
    ));

    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);

    advance_past_stall(&server).await;

    let frame = reader.expect().await?;
    assert_eq!(frame.kind(), FrameKind::Outcome);
    assert_eq!(
        TransferResult::decode_outcome(frame.payload())?,
        Err(ServiceError::TimedOut)
    );
    assert_eq!(
        server.await?.end,
        OperationEnd::Failed(ServiceError::TimedOut)
    );
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);

    stall.release_and_wait();
    wait_all_permits_free();
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_read_keeps_its_slot_until_the_worker_exits() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("cancelled-read")?;
    fs::write(root.path().join("file"), b"hello")?;
    let stall = stall_hook(Stage::Read, root.path());
    let request = TransferRequest::Get(
        TransferResource::File(RemotePath::parse("docs:/file")?),
        0,
        None,
    );
    let ((mut reader, mut writer), server) = spawn_transfer(root.path(), request)?;

    assert_eq!(reader.expect().await?.kind(), FrameKind::Accept);
    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);

    writer.frame(FrameKind::Cancel, &[]).await?;
    writer.flush().await?;
    assert_eq!(
        server.await?.end,
        OperationEnd::Failed(ServiceError::Cancelled)
    );
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);

    stall.release_and_wait();
    wait_all_permits_free();
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn saturated_slots_bound_waiting_transfers_until_a_worker_exits() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let held = BLOCKING_JOBS
        .acquire_many(u32::try_from(MAX_BLOCKING_JOBS - 1)?)
        .await?;

    let root = TempDir::new("slot-one")?;
    fs::write(root.path().join("file"), b"a")?;
    let stall1 = stall_hook(Stage::Open, root.path());
    let first_req = TransferRequest::Get(
        TransferResource::File(RemotePath::parse("docs:/file")?),
        0,
        None,
    );
    let ((mut reader1, _w1), server1) = spawn_transfer(root.path(), first_req)?;
    stall1.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), 0);

    let root2 = TempDir::new("slot-two")?;
    fs::write(root2.path().join("file"), b"b")?;
    let stall2 = stall_hook(Stage::Open, root2.path());
    let second_req = TransferRequest::Get(
        TransferResource::File(RemotePath::parse("docs:/file")?),
        0,
        None,
    );
    let ((mut reader2, _w2), server2) = spawn_transfer(root2.path(), second_req)?;
    tokio::task::yield_now().await;

    tokio::time::advance(STALL_DEADLINE + Duration::from_millis(1)).await;
    tokio::task::yield_now().await;

    assert_eq!(reader2.expect().await?.rejection()?, ServiceError::TimedOut);
    assert_eq!(
        server2.await?.end,
        OperationEnd::Rejected(ServiceError::TimedOut)
    );
    assert!(!stall2.entered.load(Ordering::Acquire));

    assert_eq!(reader1.expect().await?.rejection()?, ServiceError::TimedOut);
    assert_eq!(
        server1.await?.end,
        OperationEnd::Rejected(ServiceError::TimedOut)
    );
    stall1.release_and_wait();
    let _released2 = stall2.release.send(());
    drop(held);
    wait_all_permits_free();
    Ok(())
}
