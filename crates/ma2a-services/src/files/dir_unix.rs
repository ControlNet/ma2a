//! Directory handles on Unix: every step is an `*at` call relative to a verified parent.
//!
//! A path is never walked by name after it was checked. Each component is opened with
//! `O_DIRECTORY | O_NOFOLLOW` from the handle of its parent, so renaming or replacing an
//! ancestor with a symbolic link while an operation runs cannot redirect it outside the root.

use std::{
    ffi::OsStr,
    fs::File,
    io,
    ops::ControlFlow,
    os::{fd::OwnedFd, unix::ffi::OsStrExt as _},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use ma2a_core::service::{FileKind, ServiceError};
use rustix::{
    fs::{self as at, AtFlags, FileType, Mode, OFlags},
    io::Errno,
};

use super::entry::Entry;
use crate::fs_error;

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
const ANCESTOR: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
const ANCESTOR: OFlags = DIRECTORY;

type NameVisit<'a> = dyn FnMut(Option<&str>) -> ControlFlow<()> + 'a;
pub(super) type ListNames<'a> = dyn Fn(&Directory, &mut NameVisit<'_>) -> io::Result<()> + 'a;

#[path = "dir_unix_tree.rs"]
mod tree;

/// One open directory inside an exported root, and its logical path for journaling.
#[derive(Clone, Debug)]
pub(crate) struct Directory {
    fd: Arc<OwnedFd>,
    path: PathBuf,
}

/// Whether `errno` from `renameat2(RENAME_NOREPLACE)` / `renameatx_np(RENAME_EXCL)` means the
/// kernel or filesystem does not support no-clobber rename, so a hard-link fallback applies.
///
/// Compares raw errno values rather than matching enum constants in one pattern arm so Linux
/// (where `ENOTSUP == EOPNOTSUPP`) avoids `unreachable_patterns` while macOS (where `ENOTSUP`
/// and `EOPNOTSUPP` are distinct) matches both.
pub(crate) const fn is_noreplace_unsupported(errno: Errno) -> bool {
    let raw = errno.raw_os_error();
    raw == Errno::INVAL.raw_os_error()
        || raw == Errno::NOSYS.raw_os_error()
        || raw == Errno::OPNOTSUPP.raw_os_error()
        || raw == Errno::NOTSUP.raw_os_error()
}

fn io(errno: Errno) -> io::Error {
    io::Error::from(errno)
}

fn open_step(parent: &OwnedFd, name: &OsStr, flags: OFlags) -> Result<OwnedFd, ServiceError> {
    match at::openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => Ok(fd),
        // Platforms disagree on the errno for a final link under `O_NOFOLLOW`, so the
        // entry itself decides which refusal applies.
        Err(errno) => match at::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
                Err(ServiceError::SymlinkRefused)
            }
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) != FileType::Directory => {
                Err(ServiceError::NotADirectory)
            }
            _ => Err(fs_error::service_error(&io(errno))),
        },
    }
}

impl Directory {
    /// Opens the canonical root directory recorded at exposure time without following a link at
    /// any component.
    pub(crate) fn open_root(path: &Path) -> Result<Self, ServiceError> {
        let mut components = path.components();
        if components.next() != Some(Component::RootDir) {
            return Err(ServiceError::InvalidPath);
        }
        let parts = components
            .map(|part| match part {
                Component::Normal(name) => Ok(name),
                _ => Err(ServiceError::InvalidPath),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let fd = if let Some((last, ancestors)) = parts.split_last() {
            let mut dir =
                fs_error::map(at::openat(at::CWD, "/", ANCESTOR, Mode::empty()).map_err(io))?;
            for part in ancestors {
                dir = open_step(&dir, part, ANCESTOR)?;
            }
            open_step(&dir, last, DIRECTORY)?
        } else {
            fs_error::map(at::openat(at::CWD, "/", DIRECTORY, Mode::empty()).map_err(io))?
        };
        Ok(Self {
            fd: Arc::new(fd),
            path: path.to_path_buf(),
        })
    }

    /// Opens a child directory without following a symbolic link.
    pub(crate) fn child(&self, name: &str) -> Result<Self, ServiceError> {
        let fd = open_step(&self.fd, OsStr::new(name), DIRECTORY)?;
        Ok(Self {
            fd: Arc::new(fd),
            path: self.path.join(name),
        })
    }

    /// Returns the logical path of this directory.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Returns metadata of the directory itself.
    pub(crate) fn itself(&self) -> Result<Entry, ServiceError> {
        Ok(entry(&fs_error::map(at::fstat(&*self.fd).map_err(io))?))
    }

    /// Returns metadata of one child without following it, or `None` when absent.
    pub(crate) fn entry(&self, name: &str) -> Result<Option<Entry>, ServiceError> {
        match at::statat(&*self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(entry(&stat))),
            Err(Errno::NOENT) => Ok(None),
            Err(errno) => Err(fs_error::service_error(&io(errno))),
        }
    }

    pub(crate) fn entry_resolved(
        &self,
        name: &str,
    ) -> Result<Option<(Entry, String)>, ServiceError> {
        Ok(self.entry(name)?.map(|entry| (entry, name.to_owned())))
    }

    /// Visits every child name; names that are not UTF-8 are passed as `None`.
    /// Visits every entry name until `visit` breaks.
    pub(crate) fn for_each_name(
        &self,
        mut visit: impl FnMut(Option<&str>) -> ControlFlow<()>,
    ) -> io::Result<()> {
        for child in at::Dir::read_from(&*self.fd).map_err(io)? {
            let child = child.map_err(io)?;
            let name = child.file_name().to_bytes();
            if name != b"." && name != b".." && visit(OsStr::from_bytes(name).to_str()).is_break() {
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn mkdir(&self, name: &str) -> io::Result<()> {
        at::mkdirat(&*self.fd, name, Mode::RWXU | Mode::RWXG | Mode::RWXO).map_err(io)
    }

    pub(crate) fn remove_file(&self, name: &str) -> io::Result<()> {
        at::unlinkat(&*self.fd, name, AtFlags::empty()).map_err(io)
    }

    /// Removes a non-directory entry.
    pub(crate) fn remove_entry(&self, name: &str) -> io::Result<()> {
        self.remove_file(name)
    }

    pub(crate) fn remove_dir(&self, name: &str) -> io::Result<()> {
        at::unlinkat(&*self.fd, name, AtFlags::REMOVEDIR).map_err(io)
    }

    /// Renames `from` in this directory to `to`, replacing an existing destination.
    pub(crate) fn rename(&self, from: &str, (to, name): (&Self, &str)) -> io::Result<()> {
        at::renameat(&*self.fd, from, &*to.fd, name).map_err(io)
    }

    /// Renames `from` to `to`, failing with `already_exists` instead of replacing it.
    ///
    /// Where the host or filesystem lacks a no-clobber rename, a hard link reserves the name
    /// atomically for non-directories, and directories are refused rather than raced.
    pub(crate) fn rename_no_clobber(
        &self,
        from: &str,
        (to, name): (&Self, &str),
    ) -> Result<(), ServiceError> {
        self.rename_no_clobber_with((from, to, name), |from_dir, from_name, to_dir, to_name| {
            #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
            {
                at::renameat_with(
                    from_dir,
                    from_name,
                    to_dir,
                    to_name,
                    at::RenameFlags::NOREPLACE,
                )
            }
            #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
            {
                let _ = (from_dir, from_name, to_dir, to_name);
                Err(Errno::NOSYS)
            }
        })
    }

    fn rename_no_clobber_with(
        &self,
        (from, to, name): (&str, &Self, &str),
        noreplace: impl FnOnce(&OwnedFd, &str, &OwnedFd, &str) -> Result<(), Errno>,
    ) -> Result<(), ServiceError> {
        match noreplace(&self.fd, from, &to.fd, name) {
            Ok(()) => return Ok(()),
            Err(errno) if is_noreplace_unsupported(errno) => {}
            Err(errno) => return Err(fs_error::service_error(&io(errno))),
        }
        if self
            .entry(from)?
            .is_some_and(|entry| entry.kind == FileKind::Directory)
        {
            return Err(ServiceError::Io);
        }
        fs_error::map(at::linkat(&*self.fd, from, &*to.fd, name, AtFlags::empty()).map_err(io))?;
        if let Err(error) = self.remove_file(from) {
            let _rolled_back = to.remove_file(name);
            return Err(fs_error::service_error(&error));
        }
        Ok(())
    }

    /// Links `from` under the new name `to` in this directory.
    pub(crate) fn hard_link(&self, from: &str, to: &str) -> io::Result<()> {
        at::linkat(&*self.fd, from, &*self.fd, to, AtFlags::empty()).map_err(io)
    }

    /// Opens an existing child for reading without following it or blocking on a FIFO.
    pub(crate) fn open_file(&self, name: &str) -> io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = at::openat(&*self.fd, name, flags, Mode::empty()).map_err(io)?;
        let status = at::fcntl_getfl(&fd).map_err(io)?;
        at::fcntl_setfl(&fd, status.difference(OFlags::NONBLOCK)).map_err(io)?;
        Ok(File::from(fd))
    }

    /// Creates a child file exclusively; an existing entry or link is never reused.
    pub(crate) fn create_new(&self, name: &str) -> io::Result<File> {
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW;
        let mode = Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH;
        let fd = at::openat(&*self.fd, name, flags | OFlags::CLOEXEC, mode).map_err(io)?;
        Ok(File::from(fd))
    }

    /// Makes new directory entries durable.
    pub(crate) fn sync(&self) {
        let _synced = at::fsync(&*self.fd);
    }
}

#[cfg(test)]
#[path = "dir_unix_tests.rs"]
mod tests;

/// Converts `stat` fields whose widths differ between Unix targets.
fn entry(stat: &at::Stat) -> Entry {
    let kind = match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => FileKind::Directory,
        FileType::RegularFile => FileKind::File,
        FileType::Symlink => FileKind::Symlink,
        _ => FileKind::Other,
    };
    let seconds = i128::from(stat.st_mtime);
    let nanoseconds = i128::from(stat.st_mtime_nsec);
    let modified_ms = u64::try_from(seconds * 1_000 + nanoseconds / 1_000_000).ok();
    let writable = Mode::WUSR | Mode::WGRP | Mode::WOTH;
    Entry {
        kind,
        len: u64::try_from(i128::from(stat.st_size)).unwrap_or(0),
        modified_ms,
        read_only: !Mode::from_raw_mode(stat.st_mode).intersects(writable),
    }
}
