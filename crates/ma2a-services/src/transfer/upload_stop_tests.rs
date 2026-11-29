//! Unit tests for Runtime-stopped and dropped upload cleanup bounds.

use std::{fs, path::Path, sync::atomic::Ordering};

use ma2a_core::service::{
    FrameKind, RemotePath, ServiceError, TransferRequest, TransferResource, WriteMode,
};
use tokio_util::sync::CancellationToken;

use super::{
    BLOCKING_JOBS, MAX_BLOCKING_JOBS,
    hooks::Stage,
    test_support::{
        RecordingJournal, TEST_LOCK, TempDir, TestResult, advance_past_stall,
        spawn_transfer_with_journal, spawn_transfer_with_stop, stall_hook, wait_all_permits_free,
    },
};
use crate::report::OperationEnd;

#[tokio::test(start_paused = true)]
async fn a_stopped_upload_runs_bounded_discard_without_blocking_other_work() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("stopped-upload-stalled-discard")?;
    let journal = RecordingJournal::default();
    let stop = CancellationToken::new();
    let request = TransferRequest::Put(
        TransferResource::File(RemotePath::parse("docs:/out")?),
        5,
        WriteMode::CreateNew,
    );
    let ((mut reader, _writer), server) =
        spawn_transfer_with_stop(root.path(), request, (journal.clone(), stop.clone()))?;

    assert_eq!(reader.expect().await?.kind(), FrameKind::Accept);
    let staging = journal
        .events()
        .first()
        .ok_or("missing journal record")?
        .1
        .clone();
    assert!(Path::new(&staging).exists());

    let stall = stall_hook(Stage::Discard, root.path());
    stop.cancel();

    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);
    // Unrelated async work on this single-threaded Tokio worker advances while removal is stalled.
    let progressed = tokio::spawn(async { 42_u32 }).await?;
    assert_eq!(progressed, 42);
    assert!(Path::new(&staging).exists());
    assert_eq!(journal.events(), [("record", staging.clone(), false)]);

    advance_past_stall(&server).await;
    assert_eq!(
        server.await?.end,
        OperationEnd::Failed(ServiceError::Unavailable)
    );
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);
    assert!(Path::new(&staging).exists());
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

#[tokio::test(start_paused = true)]
async fn a_stopped_upload_with_saturated_permits_keeps_stage_and_journal() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("stopped-upload-saturated")?;
    let journal = RecordingJournal::default();
    let stop = CancellationToken::new();
    let request = TransferRequest::Put(
        TransferResource::File(RemotePath::parse("docs:/out")?),
        5,
        WriteMode::CreateNew,
    );
    let ((mut reader, _writer), server) =
        spawn_transfer_with_stop(root.path(), request, (journal.clone(), stop.clone()))?;

    assert_eq!(reader.expect().await?.kind(), FrameKind::Accept);
    let staging = journal
        .events()
        .first()
        .ok_or("missing journal record")?
        .1
        .clone();
    assert!(Path::new(&staging).exists());

    let held = BLOCKING_JOBS
        .acquire_many(u32::try_from(MAX_BLOCKING_JOBS)?)
        .await?;
    let discard_hook = stall_hook(Stage::Discard, root.path());
    stop.cancel();

    advance_past_stall(&server).await;
    assert_eq!(
        server.await?.end,
        OperationEnd::Failed(ServiceError::Unavailable)
    );
    assert!(!discard_hook.entered.load(Ordering::Acquire));
    assert!(Path::new(&staging).exists());
    assert_eq!(journal.events(), [("record", staging, false)]);

    let _released = discard_hook.release.send(());
    drop(held);
    wait_all_permits_free();
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn dropping_an_accepted_upload_future_leaves_stage_for_recovery() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("dropped-upload")?;
    let journal = RecordingJournal::default();
    let request = TransferRequest::Put(
        TransferResource::File(RemotePath::parse("docs:/out")?),
        5,
        WriteMode::CreateNew,
    );
    let ((mut reader, _writer), server) =
        spawn_transfer_with_journal(root.path(), request, journal.clone())?;

    assert_eq!(reader.expect().await?.kind(), FrameKind::Accept);
    let staging = journal
        .events()
        .first()
        .ok_or("missing journal record")?
        .1
        .clone();
    assert!(Path::new(&staging).exists());

    server.abort();
    let _aborted = server.await;
    wait_all_permits_free();

    assert!(
        Path::new(&staging).exists(),
        "dropped upload future unlinked staging file synchronously instead of leaving it for recovery"
    );
    assert_eq!(journal.events(), [("record", staging, false)]);
    Ok(())
}
