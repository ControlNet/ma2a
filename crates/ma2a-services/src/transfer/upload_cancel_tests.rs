//! Unit tests for pre-Accept upload cancellation during destination open and staging create.

use std::fs;

use ma2a_core::service::{
    FrameKind, RemotePath, ServiceError, TransferRequest, TransferResource, WriteMode,
};

use super::{
    BLOCKING_JOBS, MAX_BLOCKING_JOBS,
    hooks::Stage,
    test_support::{
        RecordingJournal, TEST_LOCK, TempDir, TestResult, spawn_transfer,
        spawn_transfer_with_journal, stall_hook, wait_all_permits_free,
    },
};
use crate::{reply::STALL_DEADLINE, report::OperationEnd};

#[tokio::test(start_paused = true)]
async fn a_cancelled_upload_rejects_during_stalled_open_and_keeps_its_slot() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("cancelled-upload-open")?;
    let stall = stall_hook(Stage::Open, root.path());
    let request = TransferRequest::Put(
        TransferResource::File(RemotePath::parse("docs:/out")?),
        5,
        WriteMode::CreateNew,
    );
    let ((mut reader, mut writer), server) = spawn_transfer(root.path(), request)?;

    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);

    let started = tokio::time::Instant::now();
    writer.frame(FrameKind::Cancel, &[]).await?;
    writer.flush().await?;

    assert_eq!(reader.expect().await?.rejection()?, ServiceError::Cancelled);
    assert_eq!(
        server.await?.end,
        OperationEnd::Rejected(ServiceError::Cancelled)
    );
    assert!(started.elapsed() < STALL_DEADLINE);
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);

    stall.release_and_wait();
    wait_all_permits_free();
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_upload_rejects_during_stalled_create_and_cleans_up() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("cancelled-upload-create")?;
    let stall = stall_hook(Stage::Create, root.path());
    let journal = RecordingJournal::default();
    let request = TransferRequest::Put(
        TransferResource::File(RemotePath::parse("docs:/out")?),
        5,
        WriteMode::CreateNew,
    );
    let ((mut reader, mut writer), server) =
        spawn_transfer_with_journal(root.path(), request, journal.clone())?;

    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);
    let staging = journal
        .events()
        .first()
        .ok_or("missing journal record")?
        .1
        .clone();

    let started = tokio::time::Instant::now();
    writer.frame(FrameKind::Cancel, &[]).await?;
    writer.flush().await?;

    assert_eq!(reader.expect().await?.rejection()?, ServiceError::Cancelled);
    assert_eq!(
        server.await?.end,
        OperationEnd::Rejected(ServiceError::Cancelled)
    );
    assert!(started.elapsed() < STALL_DEADLINE);
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);
    assert_eq!(journal.events(), [("record", staging.clone(), false)]);

    stall.release_and_wait();
    wait_all_permits_free();
    journal.wait_forgotten(1).await;
    assert_eq!(fs::read_dir(root.path())?.count(), 0);
    assert_eq!(
        journal.events(),
        [
            ("record", staging.clone(), false),
            ("forget", staging, false),
        ]
    );
    Ok(())
}
