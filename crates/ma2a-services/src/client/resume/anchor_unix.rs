//! A download's directories on Unix, held open: every helper-file operation is an `*at` call
//! relative to a directory opened once, so renaming a directory on the path afterwards cannot
//! redirect it into another directory that happens to carry the same names.

use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::fd::OwnedFd,
    path::Path,
};

use rustix::fs::{self as at, AtFlags, Mode, OFlags, Stat};

use super::NoClobber;

/// How a helper file is opened.
#[derive(Clone, Copy)]
pub(super) enum Open {
    /// An existing file, for reading only.
    Read,
    /// An existing file, for reading and writing.
    Existing,
    /// A file created when missing, kept as it is otherwise.
    Create,
    /// A file created when missing, emptied otherwise.
    Truncate,
    /// A file that must not exist yet.
    New,
}

/// One open directory.
#[derive(Debug)]
pub(super) struct Anchor {
    fd: OwnedFd,
    #[cfg(test)]
    sync_hook: Option<SyncHook>,
    #[cfg(test)]
    remove_hook: Option<RemoveHook>,
    #[cfg(test)]
    force_hard_link_fallback: bool,
}

#[cfg(test)]
struct SyncHook(std::sync::Arc<dyn Fn() -> io::Result<()> + Send + Sync>);

#[cfg(test)]
impl std::fmt::Debug for SyncHook {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SyncHook(..)")
    }
}

#[cfg(test)]
type RemoveHookFn = std::sync::Arc<dyn Fn(&OsStr) -> io::Result<()> + Send + Sync>;

#[cfg(test)]
struct RemoveHook(RemoveHookFn);

#[cfg(test)]
impl std::fmt::Debug for RemoveHook {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RemoveHook(..)")
    }
}

impl Anchor {
    /// Opens the directory at `path`, following links on the way, as the destination does.
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        Ok(Self {
            fd: at::openat(at::CWD, path, flags, Mode::empty())?,
            #[cfg(test)]
            sync_hook: None,
            #[cfg(test)]
            remove_hook: None,
            #[cfg(test)]
            force_hard_link_fallback: false,
        })
    }

    /// Opens the child directory `name`; a link, or anything but a directory, is refused.
    pub(super) fn child(&self, name: &OsStr) -> io::Result<Self> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        Ok(Self {
            fd: at::openat(&self.fd, name, flags, Mode::empty())?,
            #[cfg(test)]
            sync_hook: None,
            #[cfg(test)]
            remove_hook: None,
            #[cfg(test)]
            force_hard_link_fallback: false,
        })
    }

    /// Creates the child directory `name`, which only this account may enter.
    pub(super) fn mkdir_private(&self, name: &OsStr) -> io::Result<()> {
        Ok(at::mkdirat(&self.fd, name, Mode::RWXU)?)
    }

    /// Whether this account owns this directory and no other account may list or enter it.
    pub(super) fn is_private(&self) -> io::Result<bool> {
        let stat = at::fstat(&self.fd)?;
        let shared = stat.st_mode & 0o077 != 0;
        Ok(stat.st_uid == rustix::process::geteuid().as_raw() && !shared)
    }

    /// Opens the child file `name` without following a link; a new file is owner-only.
    pub(super) fn open_file(&self, name: &OsStr, open: Open) -> io::Result<File> {
        if matches!(open, Open::Truncate)
            && let Ok(stat) = at::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW)
            && stat.st_nlink > 1
        {
            return Err(io::Error::other(
                "refusing to truncate a helper file that shares links with another file",
            ));
        }
        let base = OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let flags = match open {
            Open::Read => OFlags::RDONLY | OFlags::NONBLOCK,
            Open::Existing => OFlags::RDWR | OFlags::NONBLOCK,
            Open::Create => OFlags::RDWR | OFlags::CREATE | OFlags::NONBLOCK,
            Open::Truncate => OFlags::RDWR | OFlags::CREATE | OFlags::TRUNC | OFlags::NONBLOCK,
            Open::New => OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NONBLOCK,
        };
        let fd = at::openat(&self.fd, name, base | flags, Mode::RUSR | Mode::WUSR)?;
        // Opened without blocking so a FIFO cannot stall the download; refused below.
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        if matches!(open, Open::Existing) && at::fstat(&file)?.st_nlink > 1 {
            return Err(io::Error::other(
                "refusing to open a helper file that shares links with another file for writing",
            ));
        }
        let status = at::fcntl_getfl(&file)?;
        at::fcntl_setfl(&file, status.difference(OFlags::NONBLOCK))?;
        Ok(file)
    }

    /// Returns whether the child `name` is a regular file, and its length, without following
    /// it, or `None` when absent.
    pub(super) fn file_kind(&self, name: &OsStr) -> io::Result<Option<(bool, u64)>> {
        match at::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => {
                let regular = at::FileType::from_raw_mode(stat.st_mode).is_file();
                Ok(Some((regular, u64::try_from(stat.st_size).unwrap_or(0))))
            }
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(errno) => Err(errno.into()),
        }
    }

    /// Whether the child `name` is, without following it, the file `held`.
    pub(super) fn names_file(&self, name: &OsStr, held: &File) -> io::Result<bool> {
        self.names(name, id_of(held)?)
    }

    /// Whether the child `name` is, without following it, the directory `held`.
    pub(super) fn names_directory(&self, name: &OsStr, held: &Self) -> io::Result<bool> {
        self.names(name, held.id()?)
    }

    /// Which directory this handle refers to.
    pub(super) fn id(&self) -> io::Result<(i128, i128)> {
        Ok(identity(&at::fstat(&self.fd)?))
    }

    /// Returns the lease key for `name` inside this directory.
    #[expect(
        clippy::unnecessary_wraps,
        clippy::unused_self,
        reason = "matches Windows signature where resolving an existing 8.3 alias queries the directory"
    )]
    pub(super) fn lease_key(&self, name: &OsStr) -> io::Result<OsString> {
        Ok(name.to_os_string())
    }

    /// Whether `path` still names this directory.
    pub(super) fn is_at(&self, path: &Path) -> io::Result<bool> {
        match at::statat(at::CWD, path, AtFlags::empty()) {
            Ok(named) => Ok(identity(&at::fstat(&self.fd)?) == identity(&named)),
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => Ok(false),
            Err(errno) => Err(errno.into()),
        }
    }

    /// Whether the child `name` is, without following it, the file identified by `held`.
    pub(super) fn names(&self, name: &OsStr, held: (i128, i128)) -> io::Result<bool> {
        match at::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(named) => Ok(identity(&named) == held),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(errno) => Err(errno.into()),
        }
    }

    /// Whether the child `name` has extra hard links or shares its inode with `other`.
    pub(super) fn is_linked(&self, name: &OsStr, other: (&Self, &OsStr)) -> io::Result<bool> {
        match at::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(stat.st_nlink > 1 || other.0.names(other.1, identity(&stat))?),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(errno) => Err(errno.into()),
        }
    }

    pub(super) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        #[cfg(test)]
        if let Some(hook) = &self.remove_hook {
            (hook.0)(name)?;
        }
        Ok(at::unlinkat(&self.fd, name, AtFlags::empty())?)
    }

    pub(super) fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        Ok(at::unlinkat(&self.fd, name, AtFlags::REMOVEDIR)?)
    }

    /// Renames `from` here to `name` in `to`, replacing an existing file there.
    pub(super) fn rename(&self, from: &OsStr, (to, name): (&Self, &OsStr)) -> io::Result<()> {
        Ok(at::renameat(&self.fd, from, &to.fd, name)?)
    }

    /// Renames `from` here to `name` in `to`, failing with `AlreadyExists` instead of
    /// replacing anything. Where the file system has no such rename, a hard link reserves the
    /// name instead; without either, the publish fails rather than risk a replacement.
    pub(super) fn rename_no_clobber(
        &self,
        from: &OsStr,
        (to, name): (&Self, &OsStr),
    ) -> io::Result<NoClobber> {
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        {
            #[cfg(test)]
            let skip_noreplace = self.force_hard_link_fallback;
            #[cfg(not(test))]
            let skip_noreplace = false;
            if !skip_noreplace {
                match at::renameat_with(&self.fd, from, &to.fd, name, at::RenameFlags::NOREPLACE) {
                    Err(
                        rustix::io::Errno::INVAL
                        | rustix::io::Errno::NOSYS
                        | rustix::io::Errno::OPNOTSUPP,
                    ) => {}
                    renamed => {
                        renamed?;
                        return Ok(NoClobber::Moved);
                    }
                }
            }
        }
        at::linkat(&self.fd, from, &to.fd, name, AtFlags::empty())?;
        match self.remove_file(from) {
            Ok(()) => Ok(NoClobber::Moved),
            Err(error) => Ok(NoClobber::LinkedSourceRemains(error)),
        }
    }

    /// Flushes changes to this directory's entries to disk.
    pub(super) fn sync(&self) -> io::Result<()> {
        #[cfg(test)]
        if let Some(hook) = &self.sync_hook {
            (hook.0)()?;
        }
        Ok(at::fsync(&self.fd)?)
    }

    #[cfg(test)]
    pub(super) fn set_fail_sync(&mut self) {
        self.set_sync_hook(|| Err(io::Error::other("injected directory sync failure")));
    }

    #[cfg(test)]
    pub(super) fn set_sync_hook(
        &mut self,
        hook: impl Fn() -> io::Result<()> + Send + Sync + 'static,
    ) {
        self.sync_hook = Some(SyncHook(std::sync::Arc::new(hook)));
    }

    #[cfg(test)]
    pub(super) fn set_remove_hook(
        &mut self,
        hook: impl Fn(&OsStr) -> io::Result<()> + Send + Sync + 'static,
    ) {
        self.remove_hook = Some(RemoveHook(std::sync::Arc::new(hook)));
    }

    #[cfg(test)]
    pub(super) const fn set_force_hard_link_fallback(&mut self) {
        self.force_hard_link_fallback = true;
    }
}

/// Which file a held handle refers to.
pub(super) fn id_of(file: &File) -> io::Result<(i128, i128)> {
    Ok(identity(&at::fstat(file)?))
}

/// The device and inode `stat` describes, widened losslessly: their types differ between
/// Unix targets, and the device number is signed on macOS.
fn identity(stat: &Stat) -> (i128, i128) {
    (i128::from(stat.st_dev), i128::from(stat.st_ino))
}
