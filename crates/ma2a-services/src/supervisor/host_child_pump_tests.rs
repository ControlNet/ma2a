//! Off-worker log pumping, backpressure, ordering, and timer progress under slow/rotating logs.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc as std_mpsc,
    },
    time::{Duration, Instant},
};

use ma2a_core::service::{
    Channel, FrameKind, LogFrom, MAX_DATA_CHUNK_LEN, ProcessId, ProcessSpec, ProcessStart,
    Termination,
};
use tokio::{
    io::AsyncWriteExt as _,
    sync::{mpsc, oneshot, watch},
};

use super::super::{
    host::{LOG_PUMP_CHUNK, Shared},
    host_attach::{self, StdinRelay},
    log::{self, LogWriter, SEGMENT_BYTES},
    proof::Credentials,
    status::{EndCause, SupervisorStatus},
};
use crate::{FrameReader, FrameWriter};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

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
    let log = LogWriter::create(&directory.0.join("log"), 8 * SEGMENT_BYTES)?;
    let spec = ProcessSpec::new(Some("true".to_owned()), Vec::new(), None)?;
    let (requests, _receiver) = mpsc::channel(16);
    let shared = Arc::new(Shared {
        credentials: Credentials::new(ProcessId::random()?, [7; 32]),
        directory: directory.0.clone(),
        start: ProcessStart::new(spec, false, u32::try_from(8 * SEGMENT_BYTES)?)?,
        status: watch::Sender::new(SupervisorStatus::Awaiting),
        output: watch::Sender::new(log.window()),
        log: Arc::new(Mutex::new(log)),
        stdin: tokio::sync::Mutex::new(None),
        writer: AtomicBool::new(false),
        requests,
        connections: AtomicUsize::new(0),
    });
    Ok((directory, shared))
}

fn tagged_chunk(tag: u8, index: u32, len: usize) -> Vec<u8> {
    let mut chunk = vec![tag; len];
    if let Some(head) = chunk.get_mut(..4) {
        head.copy_from_slice(&index.to_be_bytes());
    }
    chunk
}

fn read_all_log(log_dir: &std::path::Path) -> TestResult<(Vec<u8>, Vec<u8>)> {
    let mut cursor = 0_u64;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    loop {
        let batch = log::read(log_dir, cursor, 512 * 1024)?;
        if batch.records.is_empty() {
            return Ok((out, err));
        }
        for (channel, bytes) in batch.records {
            match channel {
                Channel::Output => out.extend_from_slice(&bytes),
                Channel::Error => err.extend_from_slice(&bytes),
                Channel::Input => return Err("unexpected input record".into()),
            }
        }
        cursor = batch.next;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pump_does_not_block_unrelated_timers_when_log_is_stalled() -> TestResult {
    let (directory, shared) = shared_fixture("pump-stall")?;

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

    let (mut out_write, out_read) = tokio::io::duplex(LOG_PUMP_CHUNK);
    let (mut err_write, err_read) = tokio::io::duplex(LOG_PUMP_CHUNK);
    let pumps = shared.log_pumps(Some(out_read), Some(err_read));

    let (out_chunks, err_chunks) = (12_u32, 2_u32);
    let producer_done = Arc::new(AtomicBool::new(false));
    let producer_flag = Arc::clone(&producer_done);
    let producer = tokio::spawn(async move {
        for index in 0..out_chunks {
            out_write
                .write_all(&tagged_chunk(b'o', index, LOG_PUMP_CHUNK))
                .await?;
        }
        for index in 0..err_chunks {
            err_write
                .write_all(&tagged_chunk(b'e', index, LOG_PUMP_CHUNK))
                .await?;
        }
        producer_flag.store(true, Ordering::Release);
        drop((out_write, err_write));
        TestResult::Ok(())
    });

    // Unrelated timers must progress while the blocking writer is stalled on `log.lock()`, and
    // backpressure must keep the large stdout burst from draining completely into memory.
    let started = Instant::now();
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "unrelated timers on current_thread runtime stalled for {elapsed:?}"
    );
    assert!(
        !producer_done.load(Ordering::Acquire),
        "bounded queue must exert backpressure while the log writer is stalled"
    );
    let _ = release_tx.send(());
    assert!(
        blocker.join().map_err(|_| "blocker panicked")?,
        "log blocker hit safety timeout because async runtime was blocked"
    );

    tokio::time::timeout(Duration::from_secs(5), producer).await???;
    pumps
        .drain(tokio::time::Instant::now() + Duration::from_secs(5))
        .await;
    shared.sync_log().await;

    let (out, err) = read_all_log(&directory.0.join("log"))?;
    assert_eq!(out.len(), usize::try_from(out_chunks)? * LOG_PUMP_CHUNK);
    assert_eq!(err.len(), usize::try_from(err_chunks)? * LOG_PUMP_CHUNK);
    for (index, slice) in out.chunks_exact(LOG_PUMP_CHUNK).enumerate() {
        assert_eq!(
            slice,
            tagged_chunk(b'o', u32::try_from(index)?, LOG_PUMP_CHUNK)
        );
    }
    for (index, slice) in err.chunks_exact(LOG_PUMP_CHUNK).enumerate() {
        assert_eq!(
            slice,
            tagged_chunk(b'e', u32::try_from(index)?, LOG_PUMP_CHUNK)
        );
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn rotating_multi_stream_output_keeps_timers_and_attach_responsive() -> TestResult {
    let (directory, shared) = shared_fixture("pump-rotate")?;
    let log_dir = directory.0.join("log");

    let (one, two) = tokio::io::duplex(MAX_DATA_CHUNK_LEN);
    let ((daemon_read, _), (host_read, host_write)) =
        (tokio::io::split(one), tokio::io::split(two));
    let mut daemon_reader = FrameReader::new(daemon_read);
    let (mut host_reader, mut host_writer) =
        (FrameReader::new(host_read), FrameWriter::new(host_write));
    let attach_shared = Arc::clone(&shared);
    let attached = tokio::spawn(async move {
        host_attach::attach(
            (&mut host_reader, &mut host_writer),
            &attach_shared,
            (LogFrom::Start, StdinRelay::Disabled),
        )
        .await
    });
    let reader_task = tokio::spawn(async move {
        assert_eq!(daemon_reader.expect().await?.kind(), FrameKind::Accept);
        let mut received = 0_u64;
        loop {
            let frame = daemon_reader.expect().await?;
            match frame.kind() {
                FrameKind::Data => received += u64::try_from(frame.data()?.1.len())?,
                FrameKind::Outcome => return TestResult::Ok(received),
                kind => return Err(format!("unexpected frame {kind:?}").into()),
            }
        }
    });

    let (mut out_write, out_read) = tokio::io::duplex(LOG_PUMP_CHUNK);
    let (mut err_write, err_read) = tokio::io::duplex(LOG_PUMP_CHUNK);
    let pumps = shared.log_pumps(Some(out_read), Some(err_read));

    let chunks_per_stream = 42_u32; // 84 * 32 KiB = 2.625 MiB (>2 segment rotations)
    let done = Arc::new(AtomicBool::new(false));
    let done_timer = Arc::clone(&done);
    let timer_task = tokio::spawn(async move {
        let mut ticks = 0_u32;
        while !done_timer.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(2)).await;
            ticks += 1;
        }
        ticks
    });

    let out_writer = tokio::spawn(async move {
        for index in 0..chunks_per_stream {
            out_write
                .write_all(&tagged_chunk(b'a', index, LOG_PUMP_CHUNK))
                .await?;
        }
        TestResult::Ok(())
    });
    let err_writer = tokio::spawn(async move {
        for index in 0..chunks_per_stream {
            err_write
                .write_all(&tagged_chunk(b'b', index, LOG_PUMP_CHUNK))
                .await?;
        }
        TestResult::Ok(())
    });
    out_writer.await??;
    err_writer.await??;
    pumps
        .drain(tokio::time::Instant::now() + Duration::from_secs(5))
        .await;
    shared.sync_log().await;
    shared
        .record(SupervisorStatus::Ended(
            Termination::Exited(0),
            EndCause::Exited,
            2,
        ))
        .await;
    done.store(true, Ordering::Release);
    assert!(timer_task.await? > 0);

    tokio::time::timeout(Duration::from_secs(10), attached).await???;
    let streamed_bytes = tokio::time::timeout(Duration::from_secs(10), reader_task).await???;
    let expected_total = u64::from(chunks_per_stream) * 2 * u64::try_from(LOG_PUMP_CHUNK)?;
    assert_eq!(streamed_bytes, expected_total);

    let segments = std::fs::read_dir(&log_dir)?.count();
    assert!(
        segments >= 3,
        "expected >= 3 rotated segments, got {segments}"
    );
    let (out, err) = read_all_log(&log_dir)?;
    assert_eq!(out.len(), usize::try_from(expected_total / 2)?);
    assert_eq!(err.len(), usize::try_from(expected_total / 2)?);
    Ok(())
}
