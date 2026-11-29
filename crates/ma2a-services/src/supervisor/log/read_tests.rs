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
