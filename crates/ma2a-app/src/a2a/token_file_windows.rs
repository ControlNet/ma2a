//! Windows-specific staging and publication pinning for the adapter's token file.

use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use ma2a_services::windows_files;

use super::STAGING_ATTEMPTS;
use crate::AppError;

/// A pinned Windows staging directory whose private ACL was verified before any token file is
/// created inside it, keeping both the parent and staging directories unmovable until removed.
pub(super) struct Stage {
    _parent_pin: File,
    staging: PathBuf,
    staging_pin: Option<File>,
    destination: PathBuf,
}

impl Stage {
    /// Creates and pins a fresh private staging directory under `parent` using the first free
    /// name in `names`.
    pub(super) fn create(
        (parent_pin, parent): (File, &Path),
        name: &OsStr,
        names: impl IntoIterator<Item = String>,
    ) -> Result<Self, AppError> {
        for candidate in names.into_iter().take(STAGING_ATTEMPTS) {
            let staging = parent.join(candidate);
            match windows_files::create_protected_dir(&staging) {
                Ok(()) => {
                    // A directory another account swapped in meanwhile is not private, and is left alone.
                    let staging_pin = windows_files::pin_private_directory(&staging)?;
                    return Ok(Self {
                        _parent_pin: parent_pin,
                        staging,
                        staging_pin: Some(staging_pin),
                        destination: parent.join(name),
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        Err(io::Error::other("no free staging name").into())
    }

    #[cfg(test)]
    pub(super) fn pin_existing(
        (parent_pin, parent): (File, &Path),
        staging: PathBuf,
        name: &OsStr,
    ) -> Result<Self, AppError> {
        let staging_pin = windows_files::pin_private_directory(&staging)?;
        Ok(Self {
            _parent_pin: parent_pin,
            staging,
            staging_pin: Some(staging_pin),
            destination: parent.join(name),
        })
    }

    #[cfg(test)]
    pub(super) fn path(&self) -> &Path {
        &self.staging
    }

    pub(super) fn staged(&self) -> PathBuf {
        self.staging.join("token")
    }

    /// Creates the staged token file with a protected ACL in the creation call, writes `token`,
    /// syncs, closes the handle, and renames it into place while keeping the staging directory
    /// pinned.
    pub(super) fn publish(self, token: &str) -> Result<(), AppError> {
        let mut file = windows_files::create_protected_file(&self.staged())?;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        // The file is opened without sharing, so it must close before rename; `self.staging_pin`
        // keeps the staging directory unmovable across the rename.
        drop(file);
        Ok(std::fs::rename(self.staged(), &self.destination)?)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _removed = std::fs::remove_file(self.staged());
        // The pin refuses removal too, so it drops just before the directory is removed.
        drop(self.staging_pin.take());
        let _removed = std::fs::remove_dir(&self.staging);
    }
}

pub(super) fn write_staged(
    parent: (File, &Path),
    (name, token): (&OsStr, &str),
    names: impl IntoIterator<Item = String>,
) -> Result<(), AppError> {
    Stage::create(parent, name, names)?.publish(token)
}

pub(super) fn acquire_init_lock(locks: &Path) -> io::Result<File> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks.join(".ma2a-a2a-init"))?;
    file.lock()?;
    Ok(file)
}

pub(super) fn lease_name(parent: &Path, name: &OsStr) -> io::Result<OsString> {
    Ok(windows_files::actual_entry_name(parent, name)?.unwrap_or_else(|| name.to_os_string()))
}
