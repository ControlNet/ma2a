//! Shared test helpers for Transfer deadline and slot-accounting unit tests.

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

use ma2a_core::{
    RequestId,
    service::{ServiceError, TransferRequest},
};
use tokio::{
    io::{DuplexStream, ReadHalf, WriteHalf},
    sync::Notify,
};
use tokio_util::sync::CancellationToken;

use super::{
    BLOCKING_JOBS, MAX_BLOCKING_JOBS, StagingJournal,
    hooks::{Stage, install},
    serve_transfer,
};
use crate::{FrameReader, FrameWriter, reply::STALL_DEADLINE, report::OperationReport};

pub(super) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub(super) type ClientIo = (
    FrameReader<ReadHalf<DuplexStream>>,
    FrameWriter<WriteHalf<DuplexStream>>,
);

pub(super) static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone)]
struct NoJournal;

impl StagingJournal for NoJournal {
    async fn record(&self, _path: &str) -> Result<(), ServiceError> {
        Ok(())
    }

    async fn forget(&self, _path: &str) {}
}

type JournalEvents = Vec<(&'static str, String, bool)>;

#[derive(Clone, Default)]
pub(super) struct RecordingJournal {
    events: Arc<Mutex<JournalEvents>>,
    forgotten: Arc<Notify>,
}

impl RecordingJournal {
    pub(super) fn events(&self) -> JournalEvents {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) async fn wait_forgotten(&self, expected: usize) {
        while self
            .events()
            .iter()
            .filter(|event| event.0 == "forget")
            .count()
            < expected
        {
            self.forgotten.notified().await;
        }
    }
}

impl StagingJournal for RecordingJournal {
    async fn record(&self, path: &str) -> Result<(), ServiceError> {
        let existed = Path::new(path).exists();
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(("record", path.to_owned(), existed));
        Ok(())
    }

    async fn forget(&self, path: &str) {
        let existed = Path::new(path).exists();
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(("forget", path.to_owned(), existed));
        self.forgotten.notify_waiters();
    }
}

pub(super) struct TempDir(PathBuf);

impl TempDir {
    pub(super) fn new(label: &str) -> TestResult<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce)?;
        let path = std::env::temp_dir().join(format!(
            "ma2a-transfer-test-{label}-{:016x}",
            u64::from_le_bytes(nonce)
        ));
        fs::create_dir(&path)?;
        Ok(Self(path.canonicalize()?))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _removed = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn spawn_transfer(
    root: &Path,
    request: TransferRequest,
) -> TestResult<(ClientIo, tokio::task::JoinHandle<OperationReport>)> {
    spawn_transfer_with_journal(root, request, NoJournal)
}

pub(super) fn spawn_transfer_with_journal<J: StagingJournal + Clone + 'static>(
    root: &Path,
    request: TransferRequest,
    journal: J,
) -> TestResult<(ClientIo, tokio::task::JoinHandle<OperationReport>)> {
    spawn_transfer_with_stop(root, request, (journal, CancellationToken::new()))
}

pub(super) fn spawn_transfer_with_stop<J: StagingJournal + Clone + 'static>(
    root: &Path,
    request: TransferRequest,
    (journal, stop): (J, CancellationToken),
) -> TestResult<(ClientIo, tokio::task::JoinHandle<OperationReport>)> {
    let (client, server) = tokio::io::duplex(1 << 20);
    let (cr, cw) = tokio::io::split(client);
    let (sr, sw) = tokio::io::split(server);
    let (mut s_reader, mut s_writer) = (FrameReader::new(sr), FrameWriter::new(sw));
    let root = root.to_path_buf();
    let request_id = RequestId::try_from([0x11; 16].as_slice())?;
    let handle = tokio::spawn(async move {
        serve_transfer(
            (root, request_id),
            (request, &journal, &stop),
            (&mut s_reader, &mut s_writer),
        )
        .await
    });
    Ok(((FrameReader::new(cr), FrameWriter::new(cw)), handle))
}

pub(super) struct StallControl {
    pub(super) entered: Arc<AtomicBool>,
    pub(super) release: mpsc::Sender<()>,
    exited: Arc<AtomicBool>,
}

impl StallControl {
    pub(super) async fn wait_entered(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !self.entered.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline, "hook never entered");
            tokio::task::yield_now().await;
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub(super) fn release_and_wait(self) {
        let _released = self.release.send(());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !self.exited.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline, "hook never exited");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

pub(super) fn stall_hook(stage: Stage, root: &Path) -> StallControl {
    let entered = Arc::new(AtomicBool::new(false));
    let entered_worker = Arc::clone(&entered);
    let exited = Arc::new(AtomicBool::new(false));
    let exited_worker = Arc::clone(&exited);
    let (release_tx, release_rx) = mpsc::channel();
    install(
        stage,
        root.to_path_buf(),
        Box::new(move || {
            entered_worker.store(true, Ordering::Release);
            let _released = release_rx.recv_timeout(Duration::from_secs(10));
            exited_worker.store(true, Ordering::Release);
        }),
    );
    StallControl {
        entered,
        release: release_tx,
        exited,
    }
}

pub(super) fn wait_all_permits_free() {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while BLOCKING_JOBS.available_permits() < MAX_BLOCKING_JOBS {
        assert!(
            std::time::Instant::now() < deadline,
            "permits stayed held: {}",
            BLOCKING_JOBS.available_permits()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

pub(super) async fn advance_past_stall(server: &tokio::task::JoinHandle<OperationReport>) {
    tokio::time::advance(STALL_DEADLINE - Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    assert!(!server.is_finished());

    tokio::time::advance(Duration::from_millis(2)).await;
    tokio::task::yield_now().await;
}
