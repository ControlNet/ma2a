//! Temporary sibling files and their atomic finalization.

use std::{
    fs::File,
    io::{ErrorKind, Write as _},
};

use ma2a_core::service::{FileKind, ServiceError, WriteMode};

use super::resolve::Directory;
use crate::fs_error;

/// A temporary file in a held directory that is removed on drop unless it was finalized.
#[derive(Debug)]
pub(crate) struct TempFile {
    directory: Directory,
    name: String,
    file: Option<File>,
    finalized: bool,
}

impl TempFile {
    /// Creates `name` exclusively inside `directory`; it never replaces an existing entry.
    pub(crate) fn create(directory: Directory, name: &str) -> Result<Self, ServiceError> {
        let file = fs_error::map(directory.create_new(name))?;
        Ok(Self {
            directory,
            name: name.to_owned(),
            file: Some(file),
            finalized: false,
        })
    }

    /// Creates a uniquely named temporary sibling for one small write.
    pub(crate) fn unique(directory: Directory) -> Result<Self, ServiceError> {
        let mut nonce = [0_u8; 12];
        getrandom::fill(&mut nonce).map_err(|_| ServiceError::Internal)?;
        Self::create(
            directory,
            &format!(".ma2a-write-{}.tmp", crate::report::hex(&nonce)),
        )
    }

    /// Appends bytes.
    pub(crate) fn write(&mut self, bytes: &[u8]) -> Result<(), ServiceError> {
        let file = self.file.as_mut().ok_or(ServiceError::Internal)?;
        fs_error::map(file.write_all(bytes))
    }

    /// Drops the open handles without unlinking the file, leaving cleanup to startup recovery.
    pub(crate) fn abandon(mut self) {
        self.finalized = true;
    }

    /// Closes the file and removes it, returning whether the staging entry is confirmed absent.
    pub(crate) fn remove(mut self) -> bool {
        drop(self.file.take());
        self.finalized = true;
        match self.directory.remove_file(&self.name) {
            Ok(()) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }

    /// Flushes content to stable storage and moves it to `destination` in the same directory.
    pub(crate) fn finalize(self, destination: &str, mode: WriteMode) -> Result<(), ServiceError> {
        self.finalize_reporting_cleanup(destination, mode).0
    }

    /// Flushes content to stable storage, publishes it to `destination`, and returns both the
    /// publication result and whether the staging name is confirmed absent in this directory.
    pub(crate) fn finalize_reporting_cleanup(
        mut self,
        destination: &str,
        mode: WriteMode,
    ) -> (Result<(), ServiceError>, bool) {
        let Some(file) = self.file.take() else {
            return (Err(ServiceError::Internal), self.remove());
        };
        if let Err(error) = fs_error::map(file.sync_all()) {
            drop(file);
            return (Err(error), self.remove());
        }
        drop(file);
        let published = match mode {
            WriteMode::Replace => replace(&self.directory, (&self.name, destination)),
            WriteMode::CreateNew => create_new_checked(&self.directory, (&self.name, destination)),
        };
        match published {
            Ok(staging_gone) => {
                self.finalized = true;
                self.directory.sync();
                (Ok(()), staging_gone)
            }
            Err(error) => (Err(error), self.remove()),
        }
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.finalized {
            let _removed = self.directory.remove_file(&self.name);
        }
    }
}

/// Publishes `temporary` under `destination` only if nothing exists there.
///
/// A hard link claims the name atomically; filesystems without hard links fall back to the
/// platform no-clobber rename.
fn remove_staging(directory: &Directory, temporary: &str) -> std::io::Result<()> {
    #[cfg(test)]
    if test_hooks::take_fail_unlink(directory.path()) {
        return Err(std::io::Error::from(ErrorKind::PermissionDenied));
    }
    directory.remove_file(temporary)
}

fn create_new(
    directory: &Directory,
    (temporary, destination): (&str, &str),
) -> Result<bool, ServiceError> {
    match directory.hard_link(temporary, destination) {
        Ok(()) => {
            let staging_gone = match remove_staging(directory, temporary) {
                Ok(()) => true,
                Err(error) if error.kind() == ErrorKind::NotFound => true,
                Err(_) => false,
            };
            Ok(staging_gone)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Err(ServiceError::AlreadyExists),
        Err(_) => directory
            .rename_no_clobber(temporary, (directory, destination))
            .map(|()| true),
    }
}

fn create_new_checked(
    directory: &Directory,
    (temporary, destination): (&str, &str),
) -> Result<bool, ServiceError> {
    match create_new(directory, (temporary, destination)) {
        Err(error @ (ServiceError::AlreadyExists | ServiceError::PermissionDenied)) => {
            // Re-check a collision so a late Windows 8.3 alias of a reserved entry reports
            // InvalidPath and a colliding entry reports AlreadyExists, while a real permission
            // refusal on an absent destination stays PermissionDenied.
            let existing = directory.entry(destination)?;
            Err(if existing.is_some() {
                ServiceError::AlreadyExists
            } else {
                error
            })
        }
        result => result,
    }
}

/// Publishes `temporary` under `destination`, using a no-clobber claim first and revalidating any
/// late collision against reserved names, non-regular entries, and short-name aliases.
fn replace(
    directory: &Directory,
    (temporary, destination): (&str, &str),
) -> Result<bool, ServiceError> {
    let mut last_error = ServiceError::AlreadyExists;
    for _ in 0..4 {
        let error = match create_new(directory, (temporary, destination)) {
            Ok(staging_gone) => return Ok(staging_gone),
            Err(error @ (ServiceError::AlreadyExists | ServiceError::PermissionDenied)) => error,
            Err(error) => return Err(error),
        };
        last_error = error;
        #[cfg(unix)]
        {
            let Some((entry, resolved)) = directory.entry_resolved(destination)? else {
                if error == ServiceError::PermissionDenied {
                    return Err(ServiceError::PermissionDenied);
                }
                continue;
            };
            entry.require(FileKind::File)?;
            return fs_error::map(directory.rename(temporary, (directory, &resolved)))
                .map(|()| true);
        }
        #[cfg(windows)]
        {
            if directory.replace_verified((temporary, directory, destination), |entry| {
                entry.require(FileKind::File)
            })? {
                return Ok(true);
            }
            if error == ServiceError::PermissionDenied && directory.entry(destination)?.is_none() {
                return Err(ServiceError::PermissionDenied);
            }
        }
    }
    Err(last_error)
}

#[cfg(test)]
impl TempFile {
    /// Causes the next post-hard-link staging unlink in `directory` to fail with permission denied.
    pub(crate) fn fail_next_staging_unlink(
        directory: &std::path::Path,
    ) -> test_hooks::FailUnlinkGuard {
        test_hooks::fail_next_staging_unlink(directory)
    }
}

#[cfg(test)]
#[path = "commit_hooks.rs"]
pub(super) mod test_hooks;

#[cfg(test)]
#[path = "commit_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "commit_windows_tests.rs"]
mod windows_tests;
