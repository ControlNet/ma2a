use ma2a_core::service::{Channel, LogWindow, Termination};

use super::super::{
    LogWriter, read,
    tests::{MIB, TempDirectory, TestResult},
};
use crate::supervisor::status::{self, EndCause, IncompleteLog, SupervisorStatus};

#[test]
fn zero_budget_read_does_not_advance_past_trailing_gap_without_scanning() -> TestResult {
    // Given: a process directory with readable output at 0..4 and a persisted TrailingGap(8).
    let root = TempDirectory::new("zero-budget-trailing-gap")?;
    std::fs::create_dir_all(&root.0)?;
    let log_dir = root.0.join("log");
    let mut writer = LogWriter::create(&log_dir, MIB)?;
    assert_eq!(writer.append(Channel::Output, b"head")?, 4);
    writer.max_file_bytes = Some(4);
    assert!(writer.append(Channel::Output, b"lost").is_err());
    writer.max_file_bytes = None;
    writer.fail_finish_marker = true;
    assert_eq!(writer.finish_or_mark_incomplete(), LogWindow::new(0, 8));
    assert_eq!(writer.incomplete(), Some(IncompleteLog::TrailingGap(8)));
    let ended = SupervisorStatus::Ended(Termination::Exited(0), EndCause::Exited, 10);
    status::write_record(&root.0, ended, writer.incomplete())?;

    // When: reading with a zero byte budget from 0 (where unread records exist) or from 4.
    let zero_at_start = read(&log_dir, 0, 0)?;
    let zero_at_tail = read(&log_dir, 4, 0)?;

    // Then: neither zero-budget read scans or jumps to gap_end.
    assert_eq!(
        (
            zero_at_start.start,
            zero_at_start.truncated,
            zero_at_start.next
        ),
        (0, false, 0)
    );
    assert!(zero_at_start.records.is_empty());
    assert_eq!(
        (
            zero_at_tail.start,
            zero_at_tail.truncated,
            zero_at_tail.next
        ),
        (4, false, 4)
    );
    assert!(zero_at_tail.records.is_empty());

    // And: non-zero reads still deliver the prefix and then report the trailing gap.
    let prefix = read(&log_dir, 0, 4)?;
    assert_eq!((prefix.start, prefix.truncated, prefix.next), (0, false, 4));
    assert_eq!(prefix.records, vec![(Channel::Output, b"head".to_vec())]);
    let gap = read(&log_dir, 4, 1)?;
    assert_eq!((gap.start, gap.truncated, gap.next), (8, true, 8));
    assert!(gap.records.is_empty());
    Ok(())
}

#[cfg(unix)]
struct RestorePermissions(std::path::PathBuf);

#[cfg(unix)]
impl Drop for RestorePermissions {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _restored = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o600));
    }
}

#[cfg(unix)]
#[test]
fn unreadable_next_segment_returns_collected_prefix_and_fails_at_boundary() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    if rustix::process::getuid().is_root() {
        return Ok(());
    }

    // Given: two rotated segments where the second segment has no read permission.
    let root = TempDirectory::new("unreadable-next-segment")?;
    std::fs::create_dir_all(&root.0)?;
    let log_dir = root.0.join("log");
    let mut writer = LogWriter::create(&log_dir, 16 * MIB)?;
    let chunk = vec![b'a'; usize::try_from(super::super::MAX_RECORD_LEN)?];
    let second = loop {
        let before = writer.window().end;
        writer.append(Channel::Output, &chunk)?;
        if before > 0 && log_dir.join(super::super::name(before)).exists() {
            break before;
        }
    };
    writer.sync()?;
    let segment1 = log_dir.join(super::super::name(second));
    std::fs::set_permissions(&segment1, std::fs::Permissions::from_mode(0o000))?;
    let _restore = RestorePermissions(segment1);

    // When: reading within one batch of the end of segment 0.
    let prefix = read(&log_dir, second - 16, 262_144)?;

    // Then: the collected prefix from segment 0 is returned up to the segment boundary.
    assert_eq!(
        (prefix.start, prefix.truncated, prefix.next),
        (second - 16, false, second)
    );
    assert_eq!(prefix.records, vec![(Channel::Output, vec![b'a'; 16])]);

    // And: starting a read at the unreadable segment boundary surfaces the I/O error.
    let boundary_err = read(&log_dir, second, 262_144).unwrap_err();
    assert_eq!(boundary_err.kind(), std::io::ErrorKind::PermissionDenied);
    Ok(())
}
