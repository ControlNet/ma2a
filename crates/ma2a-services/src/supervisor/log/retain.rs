//! Retention and staged segment cleanup for [`LogWriter`].

use std::{
    fs::{self, File},
    io::{self, Write as _},
};

use super::{LogWriter, format::name};
use crate::supervisor::status::IncompleteLog;

pub(super) fn staging_name(first: u64) -> String {
    format!("{first:020}.part")
}

#[cfg(test)]
type MarkerSyncHook = Box<dyn FnOnce(&File) -> io::Result<()>>;

#[cfg(test)]
thread_local! {
    static ON_MARKER_SYNC: std::cell::RefCell<Option<MarkerSyncHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn set_on_marker_sync(hook: MarkerSyncHook) {
    ON_MARKER_SYNC.with(|slot| *slot.borrow_mut() = Some(hook));
}

#[cfg(test)]
pub(super) fn sync_marker(marker: &File) -> io::Result<()> {
    let hook = ON_MARKER_SYNC.with(|slot| slot.borrow_mut().take());
    hook.map_or_else(|| marker.sync_all(), |hook| hook(marker))
}

#[cfg(not(test))]
pub(super) fn sync_marker(marker: &File) -> io::Result<()> {
    marker.sync_all()
}

impl LogWriter {
    pub(in crate::supervisor) fn finish_or_mark_incomplete(
        &mut self,
    ) -> ma2a_core::service::LogWindow {
        if self.finish().is_ok() {
            self.incomplete = None;
        } else {
            let next_end = self.end.saturating_add(self.discarded);
            self.incomplete = Some(if next_end > self.end {
                IncompleteLog::TrailingGap(next_end)
            } else {
                IncompleteLog::SyncFailed
            });
        }
        self.window()
    }

    pub(in crate::supervisor) const fn incomplete(&self) -> Option<IncompleteLog> {
        self.incomplete
    }

    #[cfg_attr(
        not(test),
        expect(
            clippy::unused_self,
            reason = "test builds check injected marker sync failure"
        )
    )]
    pub(super) fn sync_finish_marker(&self, marker: &File) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_finish_marker {
            return Err(io::Error::other("injected marker sync failure"));
        }
        sync_marker(marker)
    }

    pub(super) fn write_record(&mut self, record: &[u8]) -> io::Result<()> {
        let file = self
            .current
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        #[cfg(test)]
        if let Some(limit) = self.max_file_bytes {
            let position = io::Seek::stream_position(file)?;
            let room = limit.saturating_sub(position);
            if u64::try_from(record.len()).unwrap_or(u64::MAX) > room {
                let prefix = usize::try_from(room)
                    .unwrap_or(usize::MAX)
                    .min(record.len());
                if let Some(bytes) = record.get(..prefix)
                    && !bytes.is_empty()
                {
                    file.write_all(bytes)?;
                }
                return Err(io::Error::from(io::ErrorKind::FileTooLarge));
            }
        }
        file.write_all(record)
    }
    pub(super) fn usage(&self) -> (u64, usize) {
        self.segments
            .iter()
            .fold((0, 0), |(bytes, count), segment| {
                (
                    bytes + segment.file_bytes,
                    count + usize::from(segment.file_bytes > 0),
                )
            })
    }

    pub(super) fn needs_rotate(&self) -> bool {
        self.current.is_none()
            || self
                .segments
                .back()
                .is_some_and(|last| last.file_bytes >= super::SEGMENT_BYTES)
    }

    pub(super) fn retention_blocked(&self, record_bytes: u64) -> bool {
        let (retained, non_empty) = self.usage();
        if non_empty <= 1 {
            return false;
        }
        if self.discarded > 0 || self.needs_rotate() {
            retained > self.limit
        } else {
            retained.saturating_add(record_bytes) > self.limit.saturating_add(super::SEGMENT_BYTES)
        }
    }

    pub(super) fn remove_file(
        &self,
        file_name: &str,
        #[cfg_attr(
            not(test),
            expect(unused_variables, reason = "used by test delete blocking")
        )]
        key: u64,
    ) -> io::Result<()> {
        #[cfg(test)]
        if self.blocked_deletes.contains(&key) {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        match fs::remove_file(self.directory.join(file_name)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    pub(super) fn drop_staged(&mut self) -> io::Result<()> {
        let Some(first) = self.staged else {
            return Ok(());
        };
        self.remove_file(&staging_name(first), first)?;
        self.staged = None;
        Ok(())
    }

    /// Deletes oldest segments while their files hold more than the limit, record headers
    /// included, so the limit bounds the disk the log takes. A segment leaves the window only
    /// once its file is gone, so the window always matches the directory; one that cannot be
    /// deleted now stays first and is tried again after the next append.
    pub(super) fn retain(&mut self) {
        let (mut retained, mut non_empty) = self.usage();
        while retained > self.limit && self.segments.len() > 1 {
            let Some(oldest) = self.segments.front().copied() else {
                break;
            };
            if oldest.file_bytes > 0 && non_empty <= 1 {
                break;
            }
            if self.remove_file(&name(oldest.first), oldest.first).is_err() {
                break;
            }
            self.segments.pop_front();
            retained -= oldest.file_bytes;
            if oldest.file_bytes > 0 {
                non_empty -= 1;
            }
        }
    }
}
