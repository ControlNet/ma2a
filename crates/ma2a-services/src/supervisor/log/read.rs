//! Reads of a log directory, independent of its writer.

use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read as _},
    path::Path,
};

use ma2a_core::service::LogWindow;

use super::{LogRecord, content_len, name, parse, segments};
use crate::supervisor::status::{self, IncompleteLog};

fn sibling_incomplete_log(directory: &Path) -> io::Result<Option<IncompleteLog>> {
    if directory.file_name() != Some(OsStr::new("log")) {
        return Ok(None);
    }
    let Some(process_dir) = directory.parent() else {
        return Ok(None);
    };
    status::read_incomplete_log(process_dir)
}

fn sync_failed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "process log finalization failed",
    )
}

/// Output read from a log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LogRead {
    /// Cursor of the first returned byte.
    pub start: u64,
    /// Whether the requested cursor was older than the retained window.
    pub truncated: bool,
    /// Returned records, in order.
    pub records: Vec<LogRecord>,
    /// Cursor after the last returned byte.
    pub next: u64,
}

/// Returns the retained window of a log directory, or an empty window when there is none.
///
/// # Errors
/// Returns an I/O error when a segment cannot be read.
pub fn window(directory: &Path) -> io::Result<LogWindow> {
    for _ in 0..3 {
        let firsts = match segments(directory) {
            Ok(firsts) => firsts,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(LogWindow::default());
            }
            Err(error) => return Err(error),
        };
        let incomplete = sibling_incomplete_log(directory)?;
        let trailing_gap = match incomplete {
            Some(IncompleteLog::TrailingGap(gap_end)) => Some(gap_end),
            _ => None,
        };
        let (Some(first), Some(last)) = (firsts.first(), firsts.last()) else {
            return Ok(trailing_gap.map_or_else(LogWindow::default, |gap_end| {
                LogWindow::new(gap_end, gap_end)
            }));
        };
        match fs::read(directory.join(name(*last))) {
            Ok(bytes) => {
                let end = last + content_len(&parse(&bytes));
                let end = trailing_gap.map_or(end, |gap_end| end.max(gap_end));
                return Ok(LogWindow::new(*first, end));
            }
            // Retention deleted the segment between listing and reading: list again.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::from(io::ErrorKind::NotFound))
}

/// Reads at most `max` content bytes from `from`, starting at the window when `from` is older.
///
/// # Errors
/// Returns an I/O error when a segment cannot be read.
pub fn read(directory: &Path, from: u64, max: usize) -> io::Result<LogRead> {
    for _ in 0..3 {
        match read_once(directory, from, max) {
            // Retention deleted a segment between listing and reading: list again.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            result => return result,
        }
    }
    Err(io::Error::from(io::ErrorKind::NotFound))
}

fn read_once(directory: &Path, from: u64, max: usize) -> io::Result<LogRead> {
    let firsts = segments(directory)?;
    let incomplete = sibling_incomplete_log(directory)?;
    let window_start = firsts.first().copied().unwrap_or(0);
    let start = from.max(window_start);
    let mut output = LogRead {
        start,
        truncated: from < window_start,
        records: Vec::new(),
        next: start,
    };
    let mut budget = max;
    for (index, first) in firsts.iter().enumerate() {
        // A read that has all it asked for opens no further segment.
        if budget == 0 {
            break;
        }
        if firsts
            .get(index + 1)
            .is_some_and(|next| *next <= output.next)
        {
            continue;
        }
        if *first > output.next {
            // A segment between is missing, so the output is not contiguous here: stop at the
            // gap, or start past it, reported as truncated, when nothing was read yet.
            if !output.records.is_empty() {
                return Ok(output);
            }
            output.start = *first;
            output.next = *first;
            output.truncated = true;
        }
        let mut bytes = Vec::new();
        // A read that already collected a contiguous prefix returns it instead of discarding it
        // on a later segment's error; the next read starting at that boundary surfaces the error.
        let segment = File::open(directory.join(name(*first)))
            .and_then(|mut file| file.read_to_end(&mut bytes));
        if let Err(error) = segment {
            if !output.records.is_empty() {
                return Ok(output);
            }
            return Err(error);
        }
        let mut cursor = *first;
        for (channel, content) in parse(&bytes) {
            let length = u64::try_from(content.len()).unwrap_or(u64::MAX);
            let skip = usize::try_from(output.next.saturating_sub(cursor)).unwrap_or(usize::MAX);
            cursor += length;
            let Some(tail) = content.get(skip..).filter(|tail| !tail.is_empty()) else {
                continue;
            };
            let taken = tail.get(..budget.min(tail.len())).unwrap_or_default();
            if taken.is_empty() {
                return Ok(output);
            }
            budget -= taken.len();
            output.next += u64::try_from(taken.len()).unwrap_or(u64::MAX);
            output.records.push((channel, taken.to_vec()));
        }
    }
    if max > 0 && output.records.is_empty() {
        match incomplete {
            Some(IncompleteLog::SyncFailed) => return Err(sync_failed()),
            Some(IncompleteLog::TrailingGap(gap_end)) if gap_end > output.next => {
                output.start = gap_end;
                output.next = gap_end;
                output.truncated = true;
            }
            _ => {}
        }
    }
    Ok(output)
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
