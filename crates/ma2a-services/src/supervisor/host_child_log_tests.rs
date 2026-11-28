//! Supervisor log failure recovery across live and reopened attachments.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize},
        mpsc as std_mpsc,
    },
    time::{Duration, Instant},
};

use ma2a_core::service::{
    Channel, FrameKind, LogFrom, MAX_DATA_CHUNK_LEN, ProcessId, ProcessSpec, ProcessStart,
    Termination, decode_skipped,
};
use tokio::sync::{mpsc, oneshot, watch};

use super::super::{
    host::{Lifecycle, Shared},
    host_attach::{self, StdinRelay},
    log::{self, LogWriter, SEGMENT_BYTES},
    proof::Credentials,
    status::{EndCause, SupervisorStatus},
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

async fn read_attachment(reader: &mut ReadEnd) -> TestResult<(u64, Option<u64>, SupervisorStatus)> {
    assert_eq!(reader.expect().await?.kind(), FrameKind::Accept);
    let mut data_bytes = 0_u64;
    let mut skipped = None;
    loop {
        let frame = reader.expect().await?;
        match frame.kind() {
            FrameKind::Data => data_bytes += u64::try_from(frame.data()?.1.len())?,
            FrameKind::Control => skipped = Some(decode_skipped(frame.payload())?),
            FrameKind::Outcome => {
                return Ok((
                    data_bytes,
                    skipped,
                    SupervisorStatus::from_bytes(frame.payload())?,
                ));
            }
            kind => return Err(format!("unexpected {kind:?}").into()),
        }
    }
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_write_seals_segment_so_live_and_reopened_readers_see_skip() -> TestResult {
    // Given: a supervisor and a live attachment reading from start.
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)?;
    let directory = TempDirectory(std::env::temp_dir().join(format!(
        "ma2a-failed-skip-{:016x}",
        u64::from_le_bytes(nonce)
    )));
    std::fs::create_dir(&directory.0)?;
    let log_dir = directory.0.join("log");
    let log = LogWriter::create(&log_dir, 1_048_576)?;
    let spec = ProcessSpec::new(Some("true".to_owned()), Vec::new(), None)?;
    let (requests, _receiver) = mpsc::channel(1);
    let shared = std::sync::Arc::new(Shared {
        credentials: Credentials::new(ProcessId::random()?, [7; 32]),
        directory: directory.0.clone(),
        start: ProcessStart::new(spec, false, 1_048_576)?,
        status: watch::Sender::new(SupervisorStatus::Awaiting),
        output: watch::Sender::new(log.window()),
        log: std::sync::Arc::new(std::sync::Mutex::new(log)),
        stdin: tokio::sync::Mutex::new(None),
        writer: std::sync::atomic::AtomicBool::new(false),
        requests,
        connections: std::sync::atomic::AtomicUsize::new(0),
    });
    let (mut reader, mut host_reader, mut host_writer) = duplex_ends();
    let live = host_attach::attach(
        (&mut host_reader, &mut host_writer),
        &shared,
        (LogFrom::Start, StdinRelay::Disabled),
    );
    let reading = tokio::spawn(async move { read_attachment(&mut reader).await });

    // When: a chunk commits, the next chunk hits a short write and rolls back, writing resumes,
    // and the child exits.
    shared.append(Channel::Output, b"result: should ");
    shared.log.lock().unwrap().max_file_bytes = Some(27);
    shared.append(Channel::Output, b"never ");
    shared.log.lock().unwrap().max_file_bytes = None;
    shared.append(Channel::Output, b"commit\n");
    shared.sync_log().await;
    shared
        .record(SupervisorStatus::Ended(
            Termination::Exited(0),
            EndCause::Exited,
            2,
        ))
        .await;
    tokio::time::timeout(Duration::from_secs(5), live).await??;
    let (live_bytes, live_skipped, live_status) =
        tokio::time::timeout(Duration::from_secs(5), reading).await???;

    // Then: the live attachment received the skip before the resumed chunk.
    assert!(live_status.is_final(), "{live_status:?}");
    assert_eq!(live_bytes, 22);
    assert_eq!(live_skipped, Some(21));

    // And: a reopened attachment from cursor 15 also sees the skip and resumed chunk.
    let (mut reopened_reader, mut r_host_reader, mut r_host_writer) = duplex_ends();
    let reopened = host_attach::attach(
        (&mut r_host_reader, &mut r_host_writer),
        &shared,
        (LogFrom::Cursor(15), StdinRelay::Disabled),
    );
    let reopened_read = tokio::spawn(async move { read_attachment(&mut reopened_reader).await });
    tokio::time::timeout(Duration::from_secs(5), reopened).await??;
    let (reopened_bytes, reopened_skipped, reopened_status) =
        tokio::time::timeout(Duration::from_secs(5), reopened_read).await???;
    assert!(reopened_status.is_final(), "{reopened_status:?}");
    assert_eq!(reopened_bytes, 7);
    assert_eq!(reopened_skipped, Some(21));
    assert_eq!(log::window(&log_dir)?.end, 28);
    let after = log::read(&log_dir, 15, usize::MAX)?;
    assert_eq!((after.start, after.truncated, after.next), (21, true, 28));
    assert_eq!(after.records, vec![(Channel::Output, b"commit\n".to_vec())]);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn child_lifecycle_does_not_block_unrelated_timers_when_log_is_stalled() -> TestResult {
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)?;
    let directory = TempDirectory(std::env::temp_dir().join(format!(
        "ma2a-child-stall-{:016x}",
        u64::from_le_bytes(nonce)
    )));
    std::fs::create_dir(&directory.0)?;
    let log = LogWriter::create(&directory.0.join("log"), SEGMENT_BYTES)?;
    let spec = ProcessSpec::new(
        Some("sh".to_owned()),
        vec!["-c".to_owned(), "printf 'hello-from-child\\n'".to_owned()],
        None,
    )?;
    let (requests, receiver) = mpsc::channel(16);
    let shared = Arc::new(Shared {
        credentials: Credentials::new(ProcessId::random()?, [7; 32]),
        directory: directory.0.clone(),
        start: ProcessStart::new(spec, false, u32::try_from(SEGMENT_BYTES)?)?,
        status: watch::Sender::new(SupervisorStatus::Awaiting),
        output: watch::Sender::new(log.window()),
        log: Arc::new(Mutex::new(log)),
        stdin: tokio::sync::Mutex::new(None),
        writer: AtomicBool::new(false),
        requests,
        connections: AtomicUsize::new(0),
    });

    let (locked_tx, locked_rx) = oneshot::channel();
    let (release_tx, release_rx) = std_mpsc::sync_channel::<()>(1);
    let blocker_shared = Arc::clone(&shared);
    let blocker = std::thread::spawn(move || {
        let guard = blocker_shared.log.lock().unwrap();
        let _sent = locked_tx.send(());
        let released_in_time = release_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        drop(guard);
        released_in_time
    });
    locked_rx.await?;

    let lifecycle = tokio::spawn(super::lifecycle(Arc::clone(&shared), receiver));
    let (go_reply, go_answer) = oneshot::channel();
    shared.requests.send(Lifecycle::Go(go_reply)).await?;
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), go_answer).await??,
        SupervisorStatus::Running(..)
    ));

    let started = Instant::now();
    for _ in 0..15 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "unrelated timers on current_thread runtime stalled for {elapsed:?}"
    );
    let _ = release_tx.send(());
    assert!(
        blocker.join().map_err(|_| "blocker panicked")?,
        "log blocker hit safety timeout because async runtime was blocked"
    );

    tokio::time::timeout(Duration::from_secs(5), lifecycle).await??;
    let read = log::read(&directory.0.join("log"), 0, 1024)?;
    assert_eq!(
        read.records,
        vec![(Channel::Output, b"hello-from-child\n".to_vec())]
    );
    Ok(())
}
