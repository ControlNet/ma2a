//! Reader visibility across segment rotation and rollback.

use std::sync::{Arc, Mutex};

use ma2a_core::service::{Channel, LogFrom, LogWindow};

use super::{LogWriter, read, retain::set_on_marker_sync, set_after_rotate, window};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

struct TempDirectory(std::path::PathBuf);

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
fn reader_between_rotation_and_failed_first_write_never_sees_invalid_cursor() -> TestResult {
    let directory = TempDirectory::new("rotate-visibility")?;
    let mut writer = LogWriter::create(&directory.0, 1_048_576)?;

    // Fail once on an empty log so the next append rotates at cursor 4.
    writer.max_file_bytes = Some(4);
    let first_fail = writer.append(Channel::Output, b"aaaa");
    assert!(first_fail.is_err());

    let seen_empty = Arc::new(Mutex::new(None));
    let seen_empty_hook = Arc::clone(&seen_empty);
    let dir_empty = directory.0.clone();
    set_after_rotate(Box::new(move || {
        *seen_empty_hook.lock().unwrap() = Some(window(&dir_empty));
    }));

    let second_fail = writer.append(Channel::Output, b"bbbb");
    assert!(second_fail.is_err());
    writer.max_file_bytes = None;

    let seen = seen_empty
        .lock()
        .unwrap()
        .take()
        .ok_or("after_rotate did not run")??;
    let after = window(&directory.0)?;
    assert!(
        after.resolve(LogFrom::Cursor(seen.end)).is_some(),
        "cursor {} seen during rotation became invalid in {after:?}",
        seen.end
    );
    assert_eq!(seen, LogWindow::new(0, 0));

    // Also verify after a committed segment: a rotated segment stays invisible until its first
    // record completes, while finish() publishes the end-of-log gap marker.
    let populated_dir = TempDirectory::new("rotate-visibility-populated")?;
    let mut populated = LogWriter::create(&populated_dir.0, 1_048_576)?;
    assert_eq!(populated.append(Channel::Output, b"head")?, 4);
    populated.sync()?;
    populated.max_file_bytes = Some(14);
    let lost_first = populated.append(Channel::Output, b"lost");
    assert!(lost_first.is_err());

    let seen_populated = Arc::new(Mutex::new(None));
    let seen_pop_hook = Arc::clone(&seen_populated);
    let dir_pop = populated_dir.0.clone();
    set_after_rotate(Box::new(move || {
        *seen_pop_hook.lock().unwrap() = Some(window(&dir_pop));
    }));
    populated.max_file_bytes = Some(4);
    let lost_second = populated.append(Channel::Output, b"more");
    assert!(lost_second.is_err());
    populated.max_file_bytes = None;

    let seen_pop = seen_populated
        .lock()
        .unwrap()
        .take()
        .ok_or("after_rotate did not run for populated log")??;
    let after_pop = window(&populated_dir.0)?;
    assert_eq!(seen_pop, LogWindow::new(0, 4));
    assert!(after_pop.resolve(LogFrom::Cursor(seen_pop.end)).is_some());

    populated.finish()?;
    assert_eq!(window(&populated_dir.0)?, LogWindow::new(0, 12));
    let tail = read(&populated_dir.0, 4, 1024)?;
    assert_eq!((tail.start, tail.truncated, tail.next), (12, true, 12));
    assert!(tail.records.is_empty());
    Ok(())
}

#[test]
fn reader_during_failed_finish_marker_sync_never_sees_invalid_cursor() -> TestResult {
    // Empty log with a 4-byte trailing gap whose marker sync fails.
    let directory = TempDirectory::new("finish-marker-sync-empty")?;
    let mut writer = LogWriter::create(&directory.0, 1_048_576)?;
    writer.max_file_bytes = Some(4);
    assert!(writer.append(Channel::Output, b"aaaa").is_err());
    writer.max_file_bytes = None;

    let seen_empty = Arc::new(Mutex::new(None));
    let seen_hook = Arc::clone(&seen_empty);
    let dir_hook = directory.0.clone();
    set_on_marker_sync(Box::new(move |_| {
        *seen_hook.lock().unwrap() = Some(window(&dir_hook));
        Err(std::io::Error::other("injected marker sync failure"))
    }));

    assert!(writer.finish().is_err());
    let seen = seen_empty
        .lock()
        .unwrap()
        .take()
        .ok_or("marker sync hook did not run")??;
    let after = window(&directory.0)?;
    assert!(
        after.resolve(LogFrom::Cursor(seen.end)).is_some(),
        "cursor {} seen during finish marker sync became invalid in {after:?}",
        seen.end
    );
    assert_eq!(seen, LogWindow::new(0, 0));
    assert_eq!(after, LogWindow::new(0, 0));

    // A later successful finalization publishes the exact end of the discarded range.
    writer.finish()?;
    assert_eq!(writer.window(), LogWindow::new(4, 4));
    assert_eq!(window(&directory.0)?, LogWindow::new(4, 4));
    let empty_tail = read(&directory.0, 0, 1024)?;
    assert_eq!(
        (empty_tail.start, empty_tail.truncated, empty_tail.next),
        (4, true, 4)
    );
    assert!(empty_tail.records.is_empty());

    // Populated log: a failed marker sync must not expose cursor 8 before rollback, and a
    // subsequent retry succeeds even if the failed staged marker could not be removed.
    let populated_dir = TempDirectory::new("finish-marker-sync-populated")?;
    let mut populated = LogWriter::create(&populated_dir.0, 1_048_576)?;
    assert_eq!(populated.append(Channel::Output, b"head")?, 4);
    populated.sync()?;
    populated.max_file_bytes = Some(14);
    assert!(populated.append(Channel::Output, b"lost").is_err());
    populated.max_file_bytes = None;
    populated.blocked_deletes.insert(8);

    let seen_populated = Arc::new(Mutex::new(None));
    let seen_pop_hook = Arc::clone(&seen_populated);
    let dir_pop = populated_dir.0.clone();
    set_on_marker_sync(Box::new(move |_| {
        *seen_pop_hook.lock().unwrap() = Some(window(&dir_pop));
        Err(std::io::Error::other("injected marker sync failure"))
    }));

    assert!(populated.finish().is_err());
    let seen_pop = seen_populated
        .lock()
        .unwrap()
        .take()
        .ok_or("marker sync hook did not run for populated log")??;
    let after_pop = window(&populated_dir.0)?;
    assert!(
        after_pop.resolve(LogFrom::Cursor(seen_pop.end)).is_some(),
        "cursor {} seen during finish marker sync became invalid in {after_pop:?}",
        seen_pop.end
    );
    assert_eq!(seen_pop, LogWindow::new(0, 4));
    assert_eq!(after_pop, LogWindow::new(0, 4));

    populated.finish()?;
    assert_eq!(populated.window(), LogWindow::new(0, 8));
    assert_eq!(window(&populated_dir.0)?, LogWindow::new(0, 8));
    let tail = read(&populated_dir.0, 4, 1024)?;
    assert_eq!((tail.start, tail.truncated, tail.next), (8, true, 8));
    assert!(tail.records.is_empty());
    Ok(())
}
