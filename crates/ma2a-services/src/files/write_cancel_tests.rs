//! Unit tests verifying small Files writes never unlink synchronously on a Tokio worker.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use ma2a_core::service::{
    FilesRequest, FilesResult, FrameKind, RemotePath, ServiceError, WriteMode,
};

use super::{BLOCKING_JOBS, MAX_BLOCKING_JOBS, serve_files};
use crate::{FrameReader, FrameWriter, report::OperationEnd};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

static WRITE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static DISCARD_HOOK: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

pub(super) fn run_discard_hook() {
    let hook = DISCARD_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(hook) = hook {
        hook();
    }
}

struct DiscardStall {
    entered: Arc<AtomicBool>,
    release: mpsc::Sender<()>,
    exited: Arc<AtomicBool>,
}

impl DiscardStall {
    fn install() -> Self {
        let entered = Arc::new(AtomicBool::new(false));
        let entered_worker = Arc::clone(&entered);
        let exited = Arc::new(AtomicBool::new(false));
        let exited_worker = Arc::clone(&exited);
        let (release, wait) = mpsc::channel();
        *DISCARD_HOOK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(move || {
            entered_worker.store(true, Ordering::Release);
            let _released = wait.recv_timeout(Duration::from_secs(10));
            exited_worker.store(true, Ordering::Release);
        }));
        Self {
            entered,
            release,
            exited,
        }
    }

    async fn wait_entered(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !self.entered.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline, "hook never entered");
            tokio::task::yield_now().await;
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn release_and_wait(self) {
        let _released = self.release.send(());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !self.exited.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline, "hook never exited");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> TestResult<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce)?;
        let path = std::env::temp_dir().join(format!(
            "ma2a-files-write-test-{label}-{:016x}",
            u64::from_le_bytes(nonce)
        ));
        fs::create_dir(&path)?;
        Ok(Self(path.canonicalize()?))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _removed = fs::remove_dir_all(&self.0);
    }
}

fn temp_entries(dir: &Path) -> TestResult<Vec<PathBuf>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        entries.push(entry?.path());
    }
    Ok(entries)
}

fn wait_all_permits_free() {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while BLOCKING_JOBS.available_permits() < MAX_BLOCKING_JOBS {
        assert!(std::time::Instant::now() < deadline, "permits stayed held");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_small_write_removes_its_temp_file_under_a_blocking_permit() -> TestResult {
    let _guard = WRITE_TEST_LOCK.lock().await;
    let root = TempDir::new("cancel-permit")?;
    let (client, server) = tokio::io::duplex(1 << 16);
    let (cr, cw) = tokio::io::split(client);
    let (sr, sw) = tokio::io::split(server);
    let (mut client_reader, mut client_writer) = (FrameReader::new(cr), FrameWriter::new(cw));
    let (mut server_reader, mut server_writer) = (FrameReader::new(sr), FrameWriter::new(sw));
    let root_arg = root.path().to_path_buf();
    let request = FilesRequest::Write(RemotePath::parse("docs:/out")?, WriteMode::CreateNew, 5);
    let host = tokio::spawn(async move {
        serve_files(root_arg, request, (&mut server_reader, &mut server_writer)).await
    });

    assert_eq!(client_reader.expect().await?.kind(), FrameKind::Accept);
    let staged = temp_entries(root.path())?;
    assert_eq!(staged.len(), 1);
    let staging = staged.first().ok_or("missing temp file")?.clone();

    let mut held = BLOCKING_JOBS
        .acquire_many(u32::try_from(MAX_BLOCKING_JOBS)?)
        .await?;
    let stall = DiscardStall::install();
    client_writer.frame(FrameKind::Cancel, &[]).await?;
    client_writer.flush().await?;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    assert!(
        staging.exists(),
        "cancelled small write unlinked temp file without acquiring BLOCKING_JOBS"
    );
    assert!(!host.is_finished());

    let one = held.split(1);
    drop(one);
    stall.wait_entered().await;
    assert_eq!(BLOCKING_JOBS.available_permits(), 0);
    let progressed = tokio::spawn(async { 7_u32 }).await?;
    assert_eq!(progressed, 7);
    assert!(staging.exists());

    stall.release_and_wait();
    let frame = client_reader.expect().await?;
    assert_eq!(frame.kind(), FrameKind::Outcome);
    assert_eq!(
        FilesResult::decode_outcome(frame.payload())?,
        Err(ServiceError::Cancelled)
    );
    assert_eq!(
        host.await?.end,
        OperationEnd::Failed(ServiceError::Cancelled)
    );
    assert!(!staging.exists());
    drop(held);
    wait_all_permits_free();
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_dropped_small_write_never_unlinks_synchronously_when_permits_are_saturated() -> TestResult
{
    let _guard = WRITE_TEST_LOCK.lock().await;
    let root = TempDir::new("dropped-saturated")?;
    let (client, server) = tokio::io::duplex(1 << 16);
    let (cr, _cw) = tokio::io::split(client);
    let (sr, sw) = tokio::io::split(server);
    let mut client_reader = FrameReader::new(cr);
    let (mut server_reader, mut server_writer) = (FrameReader::new(sr), FrameWriter::new(sw));
    let root_arg = root.path().to_path_buf();
    let request = FilesRequest::Write(RemotePath::parse("docs:/out")?, WriteMode::CreateNew, 5);
    let host = tokio::spawn(async move {
        serve_files(root_arg, request, (&mut server_reader, &mut server_writer)).await
    });

    assert_eq!(client_reader.expect().await?.kind(), FrameKind::Accept);
    let staged = temp_entries(root.path())?;
    assert_eq!(staged.len(), 1);
    let staging = staged.first().ok_or("missing temp file")?.clone();

    let held = BLOCKING_JOBS
        .acquire_many(u32::try_from(MAX_BLOCKING_JOBS)?)
        .await?;
    host.abort();
    let _aborted = host.await;

    assert!(
        staging.exists(),
        "dropped small write unlinked temp file synchronously on Tokio worker"
    );
    drop(held);
    wait_all_permits_free();
    Ok(())
}
