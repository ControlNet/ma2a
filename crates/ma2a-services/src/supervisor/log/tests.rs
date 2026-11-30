//! Writer recovery across torn records, write failures, and retention.

use std::{io::Write as _, path::PathBuf};

use ma2a_core::service::{Channel, LogWindow};

use super::{LogWriter, MAX_RECORD_LEN, SEGMENT_BYTES, name, read, window};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const MIB: u64 = 1_048_576;

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn new(label: &str) -> std::io::Result<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
        let name = format!("ma2a-log-{label}-{:016x}", u64::from_le_bytes(nonce));
        Ok(Self(std::env::temp_dir().join(name)))
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_torn_record_that_could_not_be_cut_back_never_blocks_later_ones() -> TestResult {
    // Given: a segment with one complete record, then a torn record whose cut-back failed so the
    // writer released the handle.
    let directory = TempDirectory::new("torn-record")?;
    let mut writer = LogWriter::create(&directory.0, MIB)?;
    assert_eq!(writer.append(Channel::Output, b"OK")?, 2);
    writer.current = None;
    let mut torn = std::fs::OpenOptions::new()
        .append(true)
        .open(directory.0.join(name(0)))?;
    torn.write_all(&[1, 0, 0, 0, 9, b'L', b'O'])?;

    // When: the next record is written.
    assert_eq!(writer.append(Channel::Output, b"NEXT")?, 6);
    writer.sync()?;

    // Then: it opens a new segment and reading returns both complete records in order.
    assert_eq!(writer.window(), LogWindow::new(0, 6));
    assert_eq!(window(&directory.0)?, LogWindow::new(0, 6));
    let read = read(&directory.0, 0, 1024)?;
    assert_eq!(
        read.records,
        vec![
            (Channel::Output, b"OK".to_vec()),
            (Channel::Output, b"NEXT".to_vec()),
        ]
    );
    assert_eq!(read.next, 6);
    Ok(())
}

#[test]
fn failed_rotation_accounts_dropped_bytes_and_recovers_with_cursor_gap() -> TestResult {
    // Given: an empty log whose first segment path is blocked by a directory.
    let directory = TempDirectory::new("rotate-fail")?;
    let mut writer = LogWriter::create(&directory.0, MIB)?;
    let blocked = directory.0.join(name(0));
    std::fs::create_dir(&blocked)?;

    // When: an append fails, then the block clears and another append succeeds.
    assert!(writer.append(Channel::Output, b"lost").is_err());
    assert_eq!(writer.window(), LogWindow::new(0, 0));
    std::fs::remove_dir(&blocked)?;
    assert_eq!(writer.append(Channel::Output, b"ok")?, 6);
    writer.sync()?;

    // Then: the dropped bytes are accounted as a gap before the recovered segment.
    assert_eq!(writer.window(), LogWindow::new(4, 6));
    assert_eq!(window(&directory.0)?, LogWindow::new(4, 6));
    let output = read(&directory.0, 0, 1024)?;
    assert_eq!((output.start, output.truncated, output.next), (4, true, 6));
    assert_eq!(output.records, vec![(Channel::Output, b"ok".to_vec())]);
    Ok(())
}

#[test]
fn failed_writes_report_dropped_tail_in_window_on_finish() -> TestResult {
    // Given: a populated segment at the rotation boundary whose next segment path is blocked.
    let directory = TempDirectory::new("finish-tail")?;
    let mut writer = LogWriter::create(&directory.0, 16 * MIB)?;
    let chunk = vec![b'x'; usize::try_from(MAX_RECORD_LEN)?];
    let mut total = 0_u64;
    for _ in 0..16 {
        total = writer.append(Channel::Output, &chunk)?;
    }
    std::fs::create_dir(directory.0.join(name(total)))?;

    // When: an append fails and the writer finishes without further output.
    assert!(writer.append(Channel::Output, b"tail").is_err());
    assert_eq!(writer.window(), LogWindow::new(0, total));
    writer.finish()?;

    // Then: the live window reports the trailing dropped bytes.
    assert_eq!(writer.window(), LogWindow::new(0, total + 4));
    Ok(())
}

#[test]
fn reading_across_rotations_returns_records_in_order_under_retention() -> TestResult {
    // Given: a bounded log written across multiple rotations.
    let limit = 2 * MIB;
    let directory = TempDirectory::new("rotate-order")?;
    let mut writer = LogWriter::create(&directory.0, limit)?;
    let mut expected = Vec::new();
    for index in 0_u32..48 {
        let mut chunk = vec![b'a'; usize::try_from(MAX_RECORD_LEN)?];
        if let Some(head) = chunk.get_mut(..4) {
            head.copy_from_slice(&index.to_be_bytes());
        }
        writer.append(Channel::Output, &chunk)?;
        expected.extend_from_slice(&chunk);
    }
    writer.finish()?;

    // Then: disk usage stays bounded and reading from first_available returns every retained
    // record in exact order.
    let mut on_disk = 0_u64;
    for entry in std::fs::read_dir(&directory.0)? {
        on_disk += entry?.metadata()?.len();
    }
    assert!(
        on_disk <= limit + SEGMENT_BYTES,
        "expected <= {} bytes on disk, got {on_disk}",
        limit + SEGMENT_BYTES
    );
    let win = writer.window();
    assert_eq!(window(&directory.0)?, win);
    let mut cursor = win.first_available;
    let mut actual = Vec::new();
    while cursor < win.end {
        let batch = read(&directory.0, cursor, 262_144)?;
        assert!(!batch.truncated);
        for (_, bytes) in batch.records {
            actual.extend_from_slice(&bytes);
        }
        cursor = batch.next;
    }
    let start = usize::try_from(win.first_available)?;
    assert_eq!(Some(actual.as_slice()), expected.get(start..));
    Ok(())
}

#[cfg(windows)]
#[test]
fn windows_unshared_reader_never_blocks_writes_and_retains_on_release() -> TestResult {
    use std::os::windows::fs::OpenOptionsExt as _;

    const FILE_SHARE_READ: u32 = 1;

    // Given: a 2 MiB log whose first segment has rotated and is held open without delete sharing.
    let limit = 2 * MIB;
    let directory = TempDirectory::new("win-retention")?;
    let mut writer = LogWriter::create(&directory.0, limit)?;
    let chunk = vec![b'w'; usize::try_from(MAX_RECORD_LEN)?];
    while writer.segments.len() < 2 {
        writer.append(Channel::Output, &chunk)?;
    }
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(directory.0.join(name(0)))?;

    // When: more output is written while segment 0 cannot be deleted.
    let mut produced = writer.window().end;
    while produced < 5 * MIB {
        produced = writer.append(Channel::Output, &chunk)?;
    }
    assert_eq!(writer.window().end, produced);

    // Then: once the reader closes segment 0, the next append deletes old segments down to limit.
    drop(held);
    let final_end = writer.append(Channel::Output, b"RECOVERED")?;
    writer.sync()?;
    assert_eq!(final_end, produced + 9);
    let mut on_disk = 0_u64;
    for entry in std::fs::read_dir(&directory.0)? {
        on_disk += entry?.metadata()?.len();
    }
    assert!(
        on_disk <= limit + SEGMENT_BYTES,
        "after release: {on_disk} bytes"
    );
    Ok(())
}
