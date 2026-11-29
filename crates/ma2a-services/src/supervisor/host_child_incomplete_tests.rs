//! Incomplete terminal log reporting when finalization cannot write or sync the exit marker.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize},
    },
    time::Duration,
};

use ma2a_core::service::{
    Channel, FrameKind, LogFrom, LogWindow, MAX_DATA_CHUNK_LEN, ProcessId, ProcessSpec,
    ProcessStart, ServiceError, Termination, decode_skipped,
};
use tokio::sync::{mpsc, watch};

use super::super::{
    host::Shared,
    host_attach::{self, StdinRelay},
    log::{self, LogWriter},
    proof::Credentials,
    protocol::decode_reading,
    status::{self, EndCause, SupervisorStatus},
};
use crate::{FrameReader, FrameWriter};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type ReadEnd = FrameReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>;
type WriteEnd = FrameWriter<tokio::io::WriteHalf<tokio::io::DuplexStream>>;

struct TempDirectory(std::path::PathBuf);

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

fn shared_fixture(label: &str) -> TestResult<(TempDirectory, Arc<Shared>)> {
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)?;
    let directory = TempDirectory(
        std::env::temp_dir().join(format!("ma2a-{label}-{:016x}", u64::from_le_bytes(nonce))),
    );
    std::fs::create_dir(&directory.0)?;
    let log = LogWriter::create(&directory.0.join("log"), 1_048_576)?;
    let spec = ProcessSpec::new(Some("true".to_owned()), Vec::new(), None)?;
    let (requests, _receiver) = mpsc::channel(4);
    let shared = Arc::new(Shared {
        credentials: Credentials::new(ProcessId::random()?, [7; 32]),
        directory: directory.0.clone(),
        start: ProcessStart::new(spec, false, 1_048_576)?,
        status: watch::Sender::new(SupervisorStatus::Running(1, 1)),
        output: watch::Sender::new(log.window()),
        log: Arc::new(Mutex::new(log)),
        stdin: tokio::sync::Mutex::new(None),
        writer: AtomicBool::new(false),
        requests,
        connections: AtomicUsize::new(0),
    });
    Ok((directory, shared))
}

fn duplex_ends() -> (ReadEnd, ReadEnd, WriteEnd) {
    let (one, two) = tokio::io::duplex(MAX_DATA_CHUNK_LEN);
    let ((daemon_read, _), (host_read, host_write)) =
        (tokio::io::split(one), tokio::io::split(two));
    (
        FrameReader::new(daemon_read),
        FrameReader::new(host_read),
        FrameWriter::new(host_write),
    )
}

async fn open_live_attach(
    shared: &Arc<Shared>,
    from: LogFrom,
) -> TestResult<(
    ReadEnd,
    ((u64, u64, u64), bool),
    tokio::task::JoinHandle<Result<(), ServiceError>>,
)> {
    let (mut reader, mut host_reader, mut host_writer) = duplex_ends();
    let shared = Arc::clone(shared);
    let task = tokio::spawn(async move {
        host_attach::attach(
            (&mut host_reader, &mut host_writer),
            &shared,
            (from, StdinRelay::Disabled),
        )
        .await
    });
    let accept = tokio::time::timeout(Duration::from_secs(5), reader.expect()).await??;
    assert_eq!(accept.kind(), FrameKind::Accept);
    let reading = decode_reading(accept.payload())?;
    Ok((reader, reading, task))
}

async fn read_body(reader: &mut ReadEnd) -> TestResult<(Vec<u8>, Option<u64>, SupervisorStatus)> {
    let mut output = Vec::new();
    let mut skipped = None;
    loop {
        let frame = reader.expect().await?;
        match frame.kind() {
            FrameKind::Data => output.extend_from_slice(frame.data()?.1),
            FrameKind::Control => skipped = Some(decode_skipped(frame.payload())?),
            FrameKind::Outcome => {
                return Ok((
                    output,
                    skipped,
                    SupervisorStatus::from_bytes(frame.payload())?,
                ));
            }
            kind => return Err(format!("unexpected {kind:?}").into()),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_exit_marker_reports_incomplete_log_to_attach_and_disk_reads() -> TestResult {
    // Given: a running supervisor with an active live attachment from Start.
    let (directory, shared) = shared_fixture("failed-exit-marker")?;
    let log_dir = directory.0.join("log");
    let (mut reader, reading, live) = open_live_attach(&shared, LogFrom::Start).await?;
    assert_eq!(reading, ((0, 0, 0), false));
    let reading_task = tokio::spawn(async move { read_body(&mut reader).await });

    // When: a prefix commits, the final append fails, exit-marker sync fails, and the child exits.
    shared.append(Channel::Output, b"head");
    shared.log.lock().unwrap().max_file_bytes = Some(4);
    shared.append(Channel::Output, b"lost");
    {
        let mut log = shared.log.lock().unwrap();
        log.max_file_bytes = None;
        log.fail_finish_marker = true;
    }
    shared.sync_log().await;
    let ended = SupervisorStatus::Ended(Termination::Exited(7), EndCause::Exited, 42);
    shared.record(ended).await;

    // Then: the live attachment receives the prefix, the trailing gap, and the real exit status.
    tokio::time::timeout(Duration::from_secs(5), live).await???;
    let (live_bytes, live_skipped, live_status) =
        tokio::time::timeout(Duration::from_secs(5), reading_task).await???;
    assert_eq!(live_bytes, b"head");
    assert_eq!(live_skipped, Some(8));
    assert_eq!(live_status, ended);

    // And: a reopened attachment from the old end cursor also sees the gap and real exit status.
    let (mut reopened_reader, reopened_reading, reopened) =
        open_live_attach(&shared, LogFrom::Cursor(4)).await?;
    assert_eq!(reopened_reading, ((4, 0, 8), false));
    let (reopened_bytes, reopened_skipped, reopened_status) =
        tokio::time::timeout(Duration::from_secs(5), read_body(&mut reopened_reader)).await??;
    tokio::time::timeout(Duration::from_secs(5), reopened).await???;
    assert!(reopened_bytes.is_empty());
    assert_eq!(reopened_skipped, Some(8));
    assert_eq!(reopened_status, ended);

    // And: disk-only reads report the incomplete trailing gap while status keeps the real end.
    assert_eq!(status::read(&directory.0)?, Some(ended));
    assert_eq!(log::window(&log_dir)?, LogWindow::new(0, 8));
    let prefix = log::read(&log_dir, 0, usize::MAX)?;
    assert_eq!((prefix.start, prefix.truncated, prefix.next), (0, false, 4));
    assert_eq!(prefix.records, vec![(Channel::Output, b"head".to_vec())]);
    let tail = log::read(&log_dir, 4, usize::MAX)?;
    assert_eq!((tail.start, tail.truncated, tail.next), (8, true, 8));
    assert!(tail.records.is_empty());
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unwritable_log_dir_at_exit_reports_incomplete_log_and_real_termination() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    if rustix::process::getuid().is_root() {
        return Ok(());
    }

    // Given: a running supervisor with a live attachment whose log directory becomes unwritable.
    let (directory, shared) = shared_fixture("unwritable-log-exit")?;
    let log_dir = directory.0.join("log");
    let (mut reader, reading, live) = open_live_attach(&shared, LogFrom::Start).await?;
    assert_eq!(reading, ((0, 0, 0), false));
    let reading_task = tokio::spawn(async move { read_body(&mut reader).await });

    shared.append(Channel::Output, b"head");
    // Seal the current segment so the next append must rotate into the unwritable directory.
    shared.log.lock().unwrap().max_file_bytes = Some(4);
    shared.append(Channel::Output, b"ab");
    shared.log.lock().unwrap().max_file_bytes = None;
    std::fs::set_permissions(&log_dir, std::fs::Permissions::from_mode(0o500))?;

    // When: another append fails and finalization cannot create the exit marker.
    shared.append(Channel::Output, b"cd");
    shared.sync_log().await;
    let ended = SupervisorStatus::Ended(Termination::Exited(3), EndCause::Exited, 99);
    shared.record(ended).await;

    let result = async {
        tokio::time::timeout(Duration::from_secs(5), live).await???;
        let (live_bytes, live_skipped, live_status) =
            tokio::time::timeout(Duration::from_secs(5), reading_task).await???;
        assert_eq!(live_bytes, b"head");
        assert_eq!(live_skipped, Some(8));
        assert_eq!(live_status, ended);

        assert_eq!(status::read(&directory.0)?, Some(ended));
        assert_eq!(log::window(&log_dir)?, LogWindow::new(0, 8));
        let tail = log::read(&log_dir, 4, usize::MAX)?;
        assert_eq!((tail.start, tail.truncated, tail.next), (8, true, 8));
        assert!(tail.records.is_empty());
        TestResult::Ok(())
    }
    .await;
    let _restore = std::fs::set_permissions(&log_dir, std::fs::Permissions::from_mode(0o700));
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_exit_marker_with_empty_prefix_reports_trailing_gap() -> TestResult {
    let (directory, shared) = shared_fixture("failed-exit-empty")?;
    let log_dir = directory.0.join("log");
    let (mut reader, reading, live) = open_live_attach(&shared, LogFrom::Start).await?;
    assert_eq!(reading, ((0, 0, 0), false));
    let reading_task = tokio::spawn(async move { read_body(&mut reader).await });

    shared.log.lock().unwrap().max_file_bytes = Some(4);
    shared.append(Channel::Output, b"lost");
    {
        let mut log = shared.log.lock().unwrap();
        log.max_file_bytes = None;
        log.fail_finish_marker = true;
    }
    shared.sync_log().await;
    let ended = SupervisorStatus::Ended(Termination::Exited(5), EndCause::Exited, 55);
    shared.record(ended).await;

    tokio::time::timeout(Duration::from_secs(5), live).await???;
    let (live_bytes, live_skipped, live_status) =
        tokio::time::timeout(Duration::from_secs(5), reading_task).await???;
    assert!(live_bytes.is_empty());
    assert_eq!(live_skipped, Some(4));
    assert_eq!(live_status, ended);

    let (mut reopened_reader, reopened_reading, reopened) =
        open_live_attach(&shared, LogFrom::Cursor(0)).await?;
    assert_eq!(reopened_reading, ((4, 4, 4), true));
    let (reopened_bytes, reopened_skipped, reopened_status) =
        tokio::time::timeout(Duration::from_secs(5), read_body(&mut reopened_reader)).await??;
    tokio::time::timeout(Duration::from_secs(5), reopened).await???;
    assert!(reopened_bytes.is_empty());
    assert_eq!(reopened_skipped, None);
    assert_eq!(reopened_status, ended);

    assert_eq!(status::read(&directory.0)?, Some(ended));
    assert_eq!(log::window(&log_dir)?, LogWindow::new(4, 4));
    let tail = log::read(&log_dir, 0, usize::MAX)?;
    assert_eq!((tail.start, tail.truncated, tail.next), (4, true, 4));
    assert!(tail.records.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_final_sync_without_gap_fails_attach_and_disk_reads_while_keeping_status()
-> TestResult {
    let (directory, shared) = shared_fixture("failed-final-sync")?;
    let log_dir = directory.0.join("log");
    let (mut reader, reading, live) = open_live_attach(&shared, LogFrom::Start).await?;
    assert_eq!(reading, ((0, 0, 0), false));
    let reading_task = tokio::spawn(async move { read_body(&mut reader).await });

    shared.append(Channel::Output, b"head");
    shared.log.lock().unwrap().fail_sync = true;
    shared.sync_log().await;
    let ended = SupervisorStatus::Ended(Termination::Exited(9), EndCause::Exited, 77);
    shared.record(ended).await;

    let attach_result = tokio::time::timeout(Duration::from_secs(5), live).await??;
    assert_eq!(attach_result, Err(ServiceError::Io));
    assert!(
        tokio::time::timeout(Duration::from_secs(5), reading_task)
            .await??
            .is_err()
    );

    assert_eq!(status::read(&directory.0)?, Some(ended));
    assert!(log::window(&log_dir).is_err());
    let prefix = log::read(&log_dir, 0, usize::MAX)?;
    assert_eq!(prefix.records, vec![(Channel::Output, b"head".to_vec())]);
    assert_eq!(prefix.next, 4);
    assert_eq!(
        log::read(&log_dir, prefix.next, usize::MAX)
            .err()
            .map(|error| error.kind()),
        Some(std::io::ErrorKind::InvalidData)
    );
    Ok(())
}
