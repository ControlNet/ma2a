//! Unit tests for Transfer upload staging deadlines and committed-publish outcome rules.

use std::{fs, path::Path, sync::atomic::Ordering};

use ma2a_core::service::{
    Channel, FrameKind, RemotePath, ServiceError, TransferCommit, TransferRequest,
    TransferResource, TransferResult, WriteMode,
};

use super::{
    BLOCKING_JOBS, MAX_BLOCKING_JOBS,
    hooks::Stage,
    test_support::{
        RecordingJournal, TEST_LOCK, TempDir, TestResult, advance_past_stall, spawn_transfer,
        spawn_transfer_with_journal, stall_hook, wait_all_permits_free,
    },
};
use crate::{reply::STALL_DEADLINE, report::OperationEnd};

#[tokio::test(start_paused = true)]
async fn a_stalled_staging_write_fails_after_the_stall_deadline_and_cleans_up() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("stalled-write")?;
    let stall = stall_hook(Stage::Write, root.path());
    let journal = RecordingJournal::default();
    let request = TransferRequest::Put(
        TransferResource::File(RemotePath::parse("docs:/out")?),
        5,
        WriteMode::CreateNew,
    );
    let ((mut reader, mut writer), server) =
        spawn_transfer_with_journal(root.path(), request, journal.clone())?;

    assert_eq!(reader.expect().await?.kind(), FrameKind::Accept);
    writer.data(Channel::Input, b"hello").await?;
    writer.flush().await?;

    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);
    let staging = journal
        .events()
        .first()
        .ok_or("missing journal record")?
        .1
        .clone();
    assert!(Path::new(&staging).exists());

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
async fn discard_with_all_permits_held_queues_no_extra_worker_and_keeps_journal() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("saturated-discard")?;
    let journal = RecordingJournal::default();
    let request = TransferRequest::Put(
        TransferResource::File(RemotePath::parse("docs:/out")?),
        5,
        WriteMode::CreateNew,
    );
    let ((mut reader, mut writer), server) =
        spawn_transfer_with_journal(root.path(), request, journal.clone())?;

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
    writer.frame(FrameKind::Cancel, &[]).await?;
    writer.flush().await?;

    advance_past_stall(&server).await;
    assert_eq!(
        server.await?.end,
        OperationEnd::Failed(ServiceError::Cancelled)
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
async fn a_stalled_staging_create_keeps_journal_until_late_worker_cleans_up() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("stalled-create")?;
    let stall = stall_hook(Stage::Create, root.path());
    let journal = RecordingJournal::default();
    let request = TransferRequest::Put(
        TransferResource::File(RemotePath::parse("docs:/out")?),
        5,
        WriteMode::CreateNew,
    );
    let ((mut reader, _writer), server) =
        spawn_transfer_with_journal(root.path(), request, journal.clone())?;

    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);
    let staging = journal
        .events()
        .first()
        .ok_or("missing journal record")?
        .1
        .clone();

    advance_past_stall(&server).await;

    assert_eq!(reader.expect().await?.rejection()?, ServiceError::TimedOut);
    assert_eq!(
        server.await?.end,
        OperationEnd::Rejected(ServiceError::TimedOut)
    );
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

#[tokio::test(start_paused = true)]
async fn a_stalled_discard_keeps_journal_until_late_cleanup_finishes() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("stalled-discard")?;
    let journal = RecordingJournal::default();
    let request = TransferRequest::Put(
        TransferResource::File(RemotePath::parse("docs:/out")?),
        5,
        WriteMode::CreateNew,
    );
    let ((mut reader, mut writer), server) =
        spawn_transfer_with_journal(root.path(), request, journal.clone())?;

    assert_eq!(reader.expect().await?.kind(), FrameKind::Accept);
    let staging = journal
        .events()
        .first()
        .ok_or("missing journal record")?
        .1
        .clone();
    assert!(Path::new(&staging).exists());

    let stall = stall_hook(Stage::Discard, root.path());
    writer.frame(FrameKind::Cancel, &[]).await?;
    writer.flush().await?;

    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);

    advance_past_stall(&server).await;
    assert_eq!(
        server.await?.end,
        OperationEnd::Failed(ServiceError::Cancelled)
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
async fn a_committed_upload_publish_completes_even_past_the_stall_deadline() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("committed-publish")?;
    let stall = stall_hook(Stage::Finalize, root.path());
    let payload = b"committed";
    let request = TransferRequest::Put(
        TransferResource::File(RemotePath::parse("docs:/out")?),
        u64::try_from(payload.len())?,
        WriteMode::CreateNew,
    );
    let ((mut reader, mut writer), server) = spawn_transfer(root.path(), request)?;

    assert_eq!(reader.expect().await?.kind(), FrameKind::Accept);
    writer.data(Channel::Input, payload).await?;
    writer.end(Channel::Input).await?;
    let hash = *blake3::hash(payload).as_bytes();
    writer
        .frame(FrameKind::Control, &TransferCommit::new(hash).encode()?)
        .await?;
    writer.flush().await?;

    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);

    tokio::time::advance(STALL_DEADLINE * 2).await;
    tokio::task::yield_now().await;
    assert!(!server.is_finished());

    stall.release_and_wait();

    let frame = reader.expect().await?;
    assert_eq!(frame.kind(), FrameKind::Outcome);
    assert_eq!(
        TransferResult::decode_outcome(frame.payload())?
            .map_err(|error| format!("{error:?}"))?
            .hash,
        hash
    );
    assert_eq!(server.await?.end, OperationEnd::Completed);
    assert_eq!(fs::read(root.path().join("out"))?, payload);
    wait_all_permits_free();
    Ok(())
}
