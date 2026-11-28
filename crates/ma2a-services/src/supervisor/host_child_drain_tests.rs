//! Drain deadline behavior when the log queue is full and the writer is blocked.

use std::{
    pin::Pin,
    sync::{Arc, Mutex, PoisonError, mpsc as std_mpsc},
    task::{Context, Poll},
    time::Duration,
};

use ma2a_core::service::{
    Channel, FrameKind, LogFrom, MAX_DATA_CHUNK_LEN, ProcessId, ProcessSpec, ProcessStart,
    Termination,
};
use tokio::{
    io::{AsyncRead, AsyncWriteExt as _, DuplexStream, ReadBuf},
    sync::{Notify, mpsc, oneshot, watch},
};

use super::{
    super::{
        host::{LOG_PUMP_CHUNK, Shared},
        host_attach::{self, StdinRelay},
        log::{self, LogWriter, SEGMENT_BYTES},
        proof::Credentials,
        protocol::decode_reading,
        status::{EndCause, SupervisorStatus},
    },
    DRAIN,
};
use crate::{FrameReader, FrameWriter};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const QUEUE_PLUS_WRITER_CHUNKS: usize = 9;

struct TempDirectory(std::path::PathBuf);
impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

struct RecordingReader {
    inner: DuplexStream,
    consumed: Arc<Mutex<Vec<u8>>>,
    notify: Arc<Notify>,
    dropped: Option<oneshot::Sender<()>>,
}

impl AsyncRead for RecordingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(poll, Poll::Ready(Ok(()))) {
            let newly_read = buf.filled().get(before..).unwrap_or_default();
            if !newly_read.is_empty() {
                self.consumed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend_from_slice(newly_read);
                self.notify.notify_waiters();
            }
        }
        poll
    }
}

impl Drop for RecordingReader {
    fn drop(&mut self) {
        if let Some(tx) = self.dropped.take() {
            let _sent = tx.send(());
        }
    }
}

fn shared_fixture(label: &str) -> TestResult<(TempDirectory, Arc<Shared>)> {
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)?;
    let path =
        std::env::temp_dir().join(format!("ma2a-{label}-{:016x}", u64::from_le_bytes(nonce)));
    std::fs::create_dir(&path)?;
    let log = LogWriter::create(&path.join("log"), 8 * SEGMENT_BYTES)?;
    let spec = ProcessSpec::new(Some("true".to_owned()), Vec::new(), None)?;
    let (requests, _receiver) = mpsc::channel(16);
    let shared = Arc::new(Shared {
        credentials: Credentials::new(ProcessId::random()?, [7; 32]),
        directory: path.clone(),
        start: ProcessStart::new(spec, false, u32::try_from(8 * SEGMENT_BYTES)?)?,
        status: watch::Sender::new(SupervisorStatus::Awaiting),
        output: watch::Sender::new(log.window()),
        log: Arc::new(Mutex::new(log)),
        stdin: tokio::sync::Mutex::new(None),
        writer: std::sync::atomic::AtomicBool::new(false),
        requests,
        connections: std::sync::atomic::AtomicUsize::new(0),
    });
    Ok((TempDirectory(path), shared))
}

fn tagged_chunk(tag: u8, index: u32, len: usize) -> Vec<u8> {
    let mut chunk = vec![tag; len];
    if let Some(head) = chunk.get_mut(..4) {
        head.copy_from_slice(&index.to_be_bytes());
    }
    chunk
}

fn read_all_output(log_dir: &std::path::Path) -> TestResult<Vec<u8>> {
    let (mut cursor, mut out) = (0_u64, Vec::new());
    loop {
        let batch = log::read(log_dir, cursor, 512 * 1024)?;
        if batch.records.is_empty() {
            return Ok(out);
        }
        for (channel, bytes) in batch.records {
            if channel != Channel::Output {
                return Err("unexpected non-output record".into());
            }
            out.extend_from_slice(&bytes);
        }
        cursor = batch.next;
    }
}

async fn run_blocked_drain_scenario(
    label: &str,
    max_file_bytes_on_release: Option<u64>,
) -> TestResult<(TempDirectory, Arc<Shared>, Vec<u8>)> {
    let (directory, shared) = shared_fixture(label)?;
    let (locked_tx, locked_rx) = oneshot::channel();
    let (release_tx, release_rx) = std_mpsc::sync_channel::<()>(1);
    let blocker_shared = Arc::clone(&shared);
    let blocker = std::thread::spawn(move || {
        let mut guard = blocker_shared
            .log
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _sent = locked_tx.send(());
        let released = release_rx.recv_timeout(Duration::from_secs(10)).is_ok();
        if let Some(limit) = max_file_bytes_on_release {
            guard.max_file_bytes = Some(limit);
        }
        drop(guard);
        released
    });
    locked_rx.await?;

    let (mut out_write, out_read) = tokio::io::duplex(LOG_PUMP_CHUNK);
    let consumed = Arc::new(Mutex::new(Vec::new()));
    let notify = Arc::new(Notify::new());
    let (dropped_tx, dropped_rx) = oneshot::channel();
    let recording_read = RecordingReader {
        inner: out_read,
        consumed: Arc::clone(&consumed),
        notify: Arc::clone(&notify),
        dropped: Some(dropped_tx),
    };
    let pumps = shared.log_pumps(Some(recording_read), None::<DuplexStream>);

    let producer = tokio::spawn(async move {
        for index in 0_u32..12 {
            let chunk = tagged_chunk(b'o', index, LOG_PUMP_CHUNK);
            if out_write.write_all(&chunk).await.is_err() {
                break;
            }
        }
    });

    // Wait until the blocking writer popped chunk 0 and the bounded queue is full.
    loop {
        let notified = notify.notified();
        if consumed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
            >= QUEUE_PLUS_WRITER_CHUNKS * LOG_PUMP_CHUNK
        {
            break;
        }
        notified.await;
    }
    // Let all ready async tasks run until parked on queue backpressure / duplex space.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    let drain_deadline = tokio::time::Instant::now() + DRAIN;
    let draining = tokio::spawn(async move { pumps.drain(drain_deadline).await });
    tokio::task::yield_now().await;
    tokio::time::advance(DRAIN).await;
    dropped_rx.await?;
    assert!(
        !draining.is_finished(),
        "drain must wait for blocked writer"
    );

    let _released = release_tx.send(());
    assert!(
        blocker.join().map_err(|_| "blocker panicked")?,
        "blocker timed out"
    );
    draining.await?;
    shared.sync_log().await;
    let ended = SupervisorStatus::Ended(Termination::Exited(0), EndCause::Exited, 2);
    shared.record(ended).await;
    producer.abort();

    let expected = consumed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Ok((directory, shared, expected))
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn drain_deadline_preserves_every_consumed_chunk_when_writer_blocked_and_queue_full()
-> TestResult {
    let (directory, shared, expected) = run_blocked_drain_scenario("drain-full-ok", None).await?;
    assert!(shared.status.borrow().is_final());
    let log_dir = directory.0.join("log");
    let expected_len = u64::try_from(expected.len())?;
    assert_eq!(log::window(&log_dir)?.end, expected_len);
    assert_eq!(*shared.output.borrow(), log::window(&log_dir)?);
    assert_eq!(read_all_output(&log_dir)?, expected);
    Ok(())
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn drain_deadline_covers_consumed_chunks_with_gap_before_ended_on_write_failure() -> TestResult
{
    let (directory, shared, expected) =
        run_blocked_drain_scenario("drain-full-gap", Some(4)).await?;
    let log_dir = directory.0.join("log");
    let expected_len = u64::try_from(expected.len())?;
    assert_eq!(log::window(&log_dir)?.end, expected_len);
    assert_eq!(*shared.output.borrow(), log::window(&log_dir)?);
    let read = log::read(&log_dir, 0, usize::MAX)?;
    assert_eq!(
        (read.start, read.truncated, read.next),
        (expected_len, true, expected_len)
    );
    assert!(read.records.is_empty());

    let (one, two) = tokio::io::duplex(MAX_DATA_CHUNK_LEN);
    let ((daemon_read, _), (host_read, host_write)) =
        (tokio::io::split(one), tokio::io::split(two));
    let mut reader = FrameReader::new(daemon_read);
    let (mut host_reader, mut host_writer) =
        (FrameReader::new(host_read), FrameWriter::new(host_write));
    let attached = host_attach::attach(
        (&mut host_reader, &mut host_writer),
        &shared,
        (LogFrom::Cursor(0), StdinRelay::Disabled),
    );
    let reading = tokio::spawn(async move {
        let accept = reader.expect().await?;
        assert_eq!(accept.kind(), FrameKind::Accept);
        let reading = decode_reading(accept.payload())?;
        let outcome = reader.expect().await?;
        assert_eq!(outcome.kind(), FrameKind::Outcome);
        TestResult::Ok((reading, SupervisorStatus::from_bytes(outcome.payload())?))
    });
    attached.await?;
    let (((start, first_available, end), truncated), status) = reading.await??;
    assert!(status.is_final(), "{status:?}");
    assert_eq!(
        (start, first_available, end),
        (expected_len, expected_len, expected_len)
    );
    assert!(truncated);
    Ok(())
}
