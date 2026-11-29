//! Unit tests verifying that staging permit admission and blocking work share one stall deadline.

use std::{fs, path::Path, sync::Arc, time::Duration};

use ma2a_core::service::{
    Channel, FrameKind, RemotePath, ServiceError, TransferRequest, TransferResource,
    TransferResult, WriteMode,
};
use tokio::sync::{Notify, SemaphorePermit};

use super::{
    BLOCKING_JOBS, MAX_BLOCKING_JOBS, StagingJournal,
    hooks::Stage,
    test_support::{
        RecordingJournal, TEST_LOCK, TempDir, TestResult, spawn_transfer_with_journal, stall_hook,
        wait_all_permits_free,
    },
};
use crate::{reply::STALL_DEADLINE, report::OperationEnd};

#[derive(Clone)]
struct SaturateOnRecordJournal {
    inner: RecordingJournal,
    saturated: Arc<Notify>,
    held: Arc<tokio::sync::Mutex<Option<SemaphorePermit<'static>>>>,
}

impl StagingJournal for SaturateOnRecordJournal {
    async fn record(&self, path: &str) -> Result<(), ServiceError> {
        self.inner.record(path).await?;
        let permits = BLOCKING_JOBS
            .acquire_many(u32::try_from(MAX_BLOCKING_JOBS).unwrap_or(u32::MAX))
            .await
            .map_err(|_| ServiceError::Internal)?;
        *self.held.lock().await = Some(permits);
        self.saturated.notify_one();
        Ok(())
    }

    async fn forget(&self, path: &str) {
        self.inner.forget(path).await;
    }
}

#[tokio::test(start_paused = true)]
async fn staging_write_permit_wait_and_io_share_one_stall_deadline() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("single-deadline-write")?;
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

    let mut held = BLOCKING_JOBS
        .acquire_many(u32::try_from(MAX_BLOCKING_JOBS)?)
        .await?;
    let stall = stall_hook(Stage::Write, root.path());
    writer.data(Channel::Input, b"hello").await?;
    writer.flush().await?;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(!server.is_finished());

    tokio::time::advance(STALL_DEADLINE - Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert!(!server.is_finished());

    let admitted = held.split(1);
    drop(admitted);
    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), 0);

    tokio::time::advance(Duration::from_secs(1) + Duration::from_millis(1)).await;
    tokio::task::yield_now().await;

    let frame = tokio::time::timeout(Duration::from_millis(100), reader.expect()).await??;
    assert_eq!(frame.kind(), FrameKind::Outcome);
    assert_eq!(
        TransferResult::decode_outcome(frame.payload())?,
        Err(ServiceError::TimedOut)
    );
    assert_eq!(
        server.await?.end,
        OperationEnd::Failed(ServiceError::TimedOut)
    );

    drop(held);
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
async fn staging_create_permit_wait_and_io_share_one_stall_deadline() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    let root = TempDir::new("single-deadline-create")?;
    let inner = RecordingJournal::default();
    let saturated = Arc::new(Notify::new());
    let held_slot = Arc::new(tokio::sync::Mutex::new(None));
    let stall = stall_hook(Stage::Create, root.path());
    let request = TransferRequest::Put(
        TransferResource::File(RemotePath::parse("docs:/out")?),
        5,
        WriteMode::CreateNew,
    );
    let ((mut reader, _writer), server) = spawn_transfer_with_journal(
        root.path(),
        request,
        SaturateOnRecordJournal {
            inner: inner.clone(),
            saturated: Arc::clone(&saturated),
            held: Arc::clone(&held_slot),
        },
    )?;

    saturated.notified().await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let staging = inner
        .events()
        .first()
        .ok_or("missing journal record")?
        .1
        .clone();
    assert!(!server.is_finished());

    tokio::time::advance(STALL_DEADLINE - Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert!(!server.is_finished());

    let mut held = held_slot
        .lock()
        .await
        .take()
        .ok_or("missing held permits")?;
    let admitted = held.split(1);
    drop(admitted);
    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), 0);

    tokio::time::advance(Duration::from_secs(1) + Duration::from_millis(1)).await;
    tokio::task::yield_now().await;

    let frame = tokio::time::timeout(Duration::from_millis(100), reader.expect()).await??;
    assert_eq!(frame.rejection()?, ServiceError::TimedOut);
    assert_eq!(
        server.await?.end,
        OperationEnd::Rejected(ServiceError::TimedOut)
    );

    drop(held);
    assert_eq!(BLOCKING_JOBS.available_permits(), MAX_BLOCKING_JOBS - 1);
    assert_eq!(inner.events(), [("record", staging.clone(), false)]);

    stall.release_and_wait();
    wait_all_permits_free();
    inner.wait_forgotten(1).await;
    assert_eq!(fs::read_dir(root.path())?.count(), 0);
    assert_eq!(
        inner.events(),
        [
            ("record", staging.clone(), false),
            ("forget", staging, false),
        ]
    );
    Ok(())
}
