//! Process log write failures under Unix `RLIMIT_FSIZE`.
//!
//! Kept in its own integration test binary and serialized because `RLIMIT_FSIZE` is process-wide.
#![cfg(unix)]

#[path = "support/host.rs"]
mod support;

use std::sync::{Mutex, PoisonError};

use ma2a_core::service::{Channel, LogWindow};
use ma2a_services::supervisor::log::{self, LogWriter, MAX_RECORD_LEN, SEGMENT_BYTES};
use rustix::process::{Resource, Rlimit, Signal, getrlimit, setrlimit};
use support::{TempRoot, TestResult};

const MIB: u64 = 1_048_576;

static FSIZE_LOCK: Mutex<()> = Mutex::new(());

struct FileSizeLimitGuard {
    previous: Rlimit,
}

impl Drop for FileSizeLimitGuard {
    fn drop(&mut self) {
        let _restored = setrlimit(Resource::Fsize, self.previous);
    }
}

fn joined(read: &log::LogRead) -> Vec<u8> {
    read.records
        .iter()
        .flat_map(|(_, bytes)| bytes.iter().copied())
        .collect()
}

fn segment_files(directory: &std::path::Path) -> TestResult<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if std::path::Path::new(&name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("seg"))
        {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Runs `write` while files may grow to at most `limit` bytes, so a write past it is short.
///
/// `SIGXFSZ` is caught so the write fails with `EFBIG` instead of ending the process, and the
/// previous limit is always restored on return or unwind.
fn with_file_size_limit<T>(limit: u64, write: impl FnOnce() -> T) -> TestResult<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let _caught = runtime.block_on(async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(
            Signal::XFSZ.as_raw(),
        ))
    })?;
    let previous = getrlimit(Resource::Fsize);
    let mut lowered = previous;
    lowered.current = Some(limit);
    setrlimit(Resource::Fsize, lowered)?;
    let _guard = FileSizeLimitGuard { previous };
    Ok(write())
}

#[test]
fn a_record_cut_short_by_a_failed_write_never_corrupts_the_next_one() -> TestResult {
    let _serial = FSIZE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    // Given: one record of 2 bytes, 7 file bytes with its header.
    let root = TempRoot::new("log-short")?;
    let mut writer = LogWriter::create(root.path(), MIB)?;
    assert_eq!(writer.append(Channel::Output, b"OK")?, 2);

    // When: the next record stops after its header and 3 of its bytes, as on a full disk.
    let failed = with_file_size_limit(15, || writer.append(Channel::Output, b"LOST-RECORD"))?;
    assert!(failed.is_err(), "{failed:?}");

    // And: a later record is written in full past the failed-write gap.
    assert_eq!(writer.append(Channel::Output, b"NEXT")?, 17);
    writer.sync()?;

    // Then: the live cursor, the window on disk, and the bytes read back agree without splicing.
    assert_eq!(writer.window(), LogWindow::new(0, 17));
    assert_eq!(log::window(root.path())?, LogWindow::new(0, 17));
    let before = log::read(root.path(), 0, 1024)?;
    assert_eq!(joined(&before), b"OK");
    assert_eq!(before.next, 2);
    let after = log::read(root.path(), before.next, 1024)?;
    assert_eq!((after.start, after.truncated, after.next), (13, true, 17));
    assert_eq!(joined(&after), b"NEXT");
    Ok(())
}

#[test]
fn failed_write_records_gap_for_reopened_readers_and_exit_marker() -> TestResult {
    let _serial = FSIZE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    // Given: a prefix written before a failed mid-line write.
    let root = TempRoot::new("log-failed-gap")?;
    let mut writer = LogWriter::create(root.path(), MIB)?;
    assert_eq!(writer.append(Channel::Output, b"result: should ")?, 15);

    // When: the next chunk fails mid-write (15 content + 5 header = 20 bytes already on disk)
    // and rolls back, then writing resumes.
    let failed = with_file_size_limit(27, || writer.append(Channel::Output, b"never "))?;
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(writer.append(Channel::Output, b"commit\n")?, 28);
    writer.sync()?;

    // Then: the gap is persisted in the next segment so reopened readers see truncation, not a
    // spliced line.
    assert_eq!(writer.window(), LogWindow::new(0, 28));
    assert_eq!(log::window(root.path())?, LogWindow::new(0, 28));
    let before = log::read(root.path(), 0, 1024)?;
    assert_eq!(
        (before.start, before.truncated, before.next),
        (0, false, 15)
    );
    assert_eq!(
        before.records,
        vec![(Channel::Output, b"result: should ".to_vec())]
    );
    let after = log::read(root.path(), before.next, 1024)?;
    assert_eq!((after.start, after.truncated, after.next), (21, true, 28));
    assert_eq!(after.records, vec![(Channel::Output, b"commit\n".to_vec())]);

    // And: when no further output arrives after a failed write, finish persists the gap marker.
    let tail_root = TempRoot::new("log-failed-tail")?;
    let mut tail_writer = LogWriter::create(tail_root.path(), MIB)?;
    assert_eq!(tail_writer.append(Channel::Output, b"head")?, 4);
    let tail_failed =
        with_file_size_limit(15, || tail_writer.append(Channel::Output, b"lost-tail"))?;
    assert!(tail_failed.is_err(), "{tail_failed:?}");
    tail_writer.finish()?;

    assert_eq!(tail_writer.window(), LogWindow::new(0, 13));
    assert_eq!(log::window(tail_root.path())?, LogWindow::new(0, 13));
    let tail = log::read(tail_root.path(), 4, 1024)?;
    assert_eq!((tail.start, tail.truncated, tail.next), (13, true, 13));
    assert!(tail.records.is_empty());
    Ok(())
}

#[test]
fn repeated_failed_first_writes_coalesce_without_empty_segments() -> TestResult {
    let _serial = FSIZE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    // Given: a fresh log where every first-record write fails (e.g., EFBIG or ENOSPC on data).
    let root = TempRoot::new("log-repeated-fail-recover")?;
    let mut writer = LogWriter::create(root.path(), 0)?;

    // When: 20 appends fail on the first record.
    with_file_size_limit(4, || {
        for _ in 0..20 {
            let failed = writer.append(Channel::Output, b"aaaa");
            assert!(failed.is_err(), "{failed:?}");
        }
    })?;

    // Then: no empty segments accumulate and the cursor stays at 0 until something persists.
    assert!(
        segment_files(root.path())?.is_empty(),
        "expected 0 segments, found {:?}",
        segment_files(root.path())?
    );
    assert_eq!(writer.window(), LogWindow::new(0, 0));
    assert_eq!(log::window(root.path())?, LogWindow::new(0, 0));

    // When: writes recover and a record persists.
    assert_eq!(writer.append(Channel::Output, b"ok")?, 82);
    writer.sync()?;

    // Then: only the recovered segment exists at the exact skip cursor 80..82.
    assert_eq!(segment_files(root.path())?, vec![format!("{:020}.seg", 80)]);
    assert_eq!(writer.window(), LogWindow::new(80, 82));
    assert_eq!(log::window(root.path())?, LogWindow::new(80, 82));
    let read = log::read(root.path(), 0, 1024)?;
    assert_eq!((read.start, read.truncated, read.next), (80, true, 82));
    assert_eq!(read.records, vec![(Channel::Output, b"ok".to_vec())]);
    Ok(())
}

#[test]
fn repeated_failed_first_writes_coalesce_into_single_exit_marker() -> TestResult {
    let _serial = FSIZE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    // Given: a fresh log whose 128 appends all fail on the first record.
    let root = TempRoot::new("log-repeated-fail-exit")?;
    let mut writer = LogWriter::create(root.path(), 0)?;
    with_file_size_limit(4, || {
        for _ in 0..128 {
            let failed = writer.append(Channel::Output, b"aaaa");
            assert!(failed.is_err(), "{failed:?}");
        }
    })?;
    assert!(segment_files(root.path())?.is_empty());
    assert_eq!(writer.window(), LogWindow::new(0, 0));

    // When: the writer finishes without any subsequent output.
    writer.finish()?;

    // Then: a single exit marker records the 512-byte skip cursor.
    assert_eq!(
        segment_files(root.path())?,
        vec![format!("{:020}.seg", 512)]
    );
    assert_eq!(writer.window(), LogWindow::new(512, 512));
    assert_eq!(log::window(root.path())?, LogWindow::new(512, 512));
    let read = log::read(root.path(), 0, 1024)?;
    assert_eq!((read.start, read.truncated, read.next), (512, true, 512));
    assert!(read.records.is_empty());
    Ok(())
}

#[test]
fn failed_write_after_rotation_at_minimum_limit_preserves_retained_segment() -> TestResult {
    let _serial = FSIZE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    // Given: a log with minimum limit SEGMENT_BYTES whose sole segment S0 just crossed it.
    let root = TempRoot::new("log-min-limit-fail")?;
    let mut writer = LogWriter::create(root.path(), SEGMENT_BYTES)?;
    let chunk = vec![b'x'; usize::try_from(MAX_RECORD_LEN)?];
    let mut total = 0_u64;
    for _ in 0..16 {
        total = writer.append(Channel::Output, &chunk)?;
    }
    assert_eq!(total, 1_048_560);
    assert_eq!(segment_files(root.path())?, vec![format!("{:020}.seg", 0)]);

    // When: the first append after rotation fails, then the writer finishes (and finishes again).
    let failed = with_file_size_limit(4, || writer.append(Channel::Output, b"aaaa"))?;
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(segment_files(root.path())?, vec![format!("{:020}.seg", 0)]);
    assert_eq!(writer.window(), LogWindow::new(0, total));

    writer.finish()?;
    writer.finish()?;

    // Then: S0 is preserved alongside the exit gap marker at total + 4.
    assert_eq!(
        segment_files(root.path())?,
        vec![format!("{:020}.seg", 0), format!("{:020}.seg", total + 4)]
    );
    assert_eq!(writer.window(), LogWindow::new(0, total + 4));
    assert_eq!(log::window(root.path())?, LogWindow::new(0, total + 4));

    let retained = log::read(root.path(), 0, usize::MAX)?;
    assert_eq!(
        (retained.start, retained.truncated, retained.next),
        (0, false, total)
    );
    assert_eq!(joined(&retained).len(), usize::try_from(total)?);

    let gap = log::read(root.path(), total, usize::MAX)?;
    assert_eq!(
        (gap.start, gap.truncated, gap.next),
        (total + 4, true, total + 4)
    );
    assert!(gap.records.is_empty());

    // And: when output recovers after failed rotations instead of exiting, S1 persists past the
    // coalesced gap before S0 is retired.
    let recover_root = TempRoot::new("log-min-limit-recover")?;
    let mut recover_writer = LogWriter::create(recover_root.path(), SEGMENT_BYTES)?;
    for _ in 0..16 {
        recover_writer.append(Channel::Output, &chunk)?;
    }
    for _ in 0..3 {
        let err = with_file_size_limit(4, || recover_writer.append(Channel::Output, b"aaaa"))?;
        assert!(err.is_err(), "{err:?}");
    }
    assert_eq!(
        segment_files(recover_root.path())?,
        vec![format!("{:020}.seg", 0)]
    );
    assert_eq!(recover_writer.window(), LogWindow::new(0, total));

    let resumed = recover_writer.append(Channel::Output, b"ok")?;
    recover_writer.sync()?;
    assert_eq!(resumed, total + 14);
    assert_eq!(
        segment_files(recover_root.path())?,
        vec![format!("{:020}.seg", total + 12)]
    );
    assert_eq!(
        recover_writer.window(),
        LogWindow::new(total + 12, total + 14)
    );
    let after = log::read(recover_root.path(), 0, 1024)?;
    assert_eq!(
        (after.start, after.truncated, after.next),
        (total + 12, true, total + 14)
    );
    assert_eq!(after.records, vec![(Channel::Output, b"ok".to_vec())]);
    Ok(())
}
