//! Windows-specific staging and publication pinning for the adapter's token file.

use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Write as _},
    os::windows::{ffi::OsStrExt as _, fs::OpenOptionsExt as _},
    path::{Path, PathBuf},
};

use ma2a_services::windows_files;
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

use super::STAGING_ATTEMPTS;
use crate::AppError;

const INIT_LOCK: &str = ".ma2a-a2a-init";
const PUBLISH_ATTEMPTS: usize = 4;

/// A pinned Windows staging directory whose private ACL was verified before any token file is
/// created inside it, keeping both the parent and staging directories unmovable until removed.
pub(super) struct Stage {
    _parent_pin: File,
    parent: PathBuf,
    name: OsString,
    staging: PathBuf,
    staging_pin: Option<File>,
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
                        parent: parent.to_path_buf(),
                        name: name.to_os_string(),
                        staging,
                        staging_pin: Some(staging_pin),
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
            parent: parent.to_path_buf(),
            name: name.to_os_string(),
            staging,
            staging_pin: Some(staging_pin),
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
    /// syncs, closes the handle, and publishes it while keeping the staging directory pinned.
    pub(super) fn publish(self, token: &str) -> Result<(), AppError> {
        let staged = self.staged();
        let mut file = windows_files::create_protected_file(&staged)?;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        // The file is opened without sharing, so it must close before rename; `self.staging_pin`
        // keeps the staging directory unmovable across the rename.
        drop(file);
        publish_file(&staged, &self.parent, &self.name)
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

/// Holds the lock directory pin and initialization lock across claim setup, removing any lock
/// directory or init-lock file this call created if the claim is refused before taking a lease.
pub(super) struct LocksGuard {
    locks: PathBuf,
    locks_pin: Option<File>,
    init_lock: Option<File>,
    created_locks: bool,
    created_init: bool,
    keep: bool,
}

impl LocksGuard {
    pub(super) const fn keep_locks(&mut self) {
        self.keep = true;
    }

    pub(super) fn into_pin(mut self) -> io::Result<File> {
        self.keep = true;
        drop(self.init_lock.take());
        self.locks_pin
            .take()
            .ok_or_else(|| io::Error::other("missing lock directory pin"))
    }
}

impl Drop for LocksGuard {
    fn drop(&mut self) {
        if !self.keep {
            drop(self.init_lock.take());
            if self.created_init {
                let _removed = std::fs::remove_file(self.locks.join(INIT_LOCK));
            }
            drop(self.locks_pin.take());
            if self.created_locks {
                let _removed = std::fs::remove_dir(&self.locks);
            }
        }
    }
}

pub(super) fn prepare_locks(
    parent: &Path,
    locks: &Path,
    name: &OsStr,
) -> Result<(LocksGuard, OsString), AppError> {
    if super::is_reserved(&lease_name(parent, name)?) {
        return Err(super::reserved_name_error());
    }
    if !ma2a_store::is_local_absolute(locks) {
        ma2a_store::ensure_private_directory(locks, "A2A lock directory")
            .map_err(super::store_error)?;
    }
    let created_locks = match windows_files::create_protected_dir(locks) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(error.into()),
    };
    ma2a_store::ensure_private_directory(locks, "A2A lock directory")
        .map_err(super::store_error)?;
    let locks_pin = windows_files::pin_private_directory(locks)?;
    let mut guard = LocksGuard {
        locks: locks.to_path_buf(),
        locks_pin: Some(locks_pin),
        init_lock: None,
        created_locks,
        created_init: false,
        keep: false,
    };
    let (init_lock, created_init) = acquire_init_lock(locks)?;
    guard.init_lock = Some(init_lock);
    guard.created_init = created_init;
    let resolved = lease_name(parent, name)?;
    if super::is_reserved(&resolved) {
        return Err(super::reserved_name_error());
    }
    Ok((guard, resolved))
}

pub(super) fn write_staged(
    parent: (File, &Path),
    (name, token): (&OsStr, &str),
    names: impl IntoIterator<Item = String>,
) -> Result<(), AppError> {
    Stage::create(parent, name, names)?.publish(token)
}

fn publish_file(staged: &Path, parent: &Path, name: &OsStr) -> Result<(), AppError> {
    let destination = parent.join(name);
    let mut last_error = None;
    for _ in 0..PUBLISH_ATTEMPTS {
        match windows_files::rename_no_clobber(staged, &destination) {
            Ok(()) => return Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
                ) =>
            {
                let Some(resolved) = windows_files::actual_entry_name(parent, name)? else {
                    if error.kind() == io::ErrorKind::PermissionDenied {
                        return Err(error.into());
                    }
                    last_error = Some(error);
                    continue;
                };
                if super::is_reserved(&resolved) {
                    return Err(super::reserved_name_error());
                }
                if !same_windows_name(&resolved, name) {
                    return Err(AppError::Usage(
                        "another entry now uses this token file's short name; give this adapter its full --token-file name",
                    ));
                }
                return Ok(std::fs::rename(staged, parent.join(resolved))?);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(last_error
        .unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists))
        .into())
}

fn acquire_init_lock(locks: &Path) -> io::Result<(File, bool)> {
    let path = locks.join(INIT_LOCK);
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    let (file, created) = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(share)
        .open(&path)
    {
        Ok(file) => (file, true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(share)
                .open(&path)?,
            false,
        ),
        Err(error) => return Err(error),
    };
    if let Err(error) = file.lock() {
        drop(file);
        if created {
            let _removed = std::fs::remove_file(&path);
        }
        return Err(error);
    }
    Ok((file, created))
}

fn utf16_folded(
    units: &[u16],
) -> impl Iterator<Item = Result<char, std::char::DecodeUtf16Error>> + '_ {
    char::decode_utf16(units.iter().copied()).flat_map(|res| {
        let (first, rest) = match res {
            Ok(ch) => {
                let mut upper = ch.to_uppercase();
                (upper.next().map(Ok), Some(upper))
            }
            Err(surrogate) => (Some(Err(surrogate)), None),
        };
        first.into_iter().chain(rest.into_iter().flatten().map(Ok))
    })
}

fn same_windows_name(left: &OsStr, right: &OsStr) -> bool {
    let left_units = left.encode_wide().collect::<Vec<_>>();
    let right_units = right.encode_wide().collect::<Vec<_>>();
    utf16_folded(&left_units).eq(utf16_folded(&right_units))
}

pub(super) fn lease_name(parent: &Path, name: &OsStr) -> io::Result<OsString> {
    Ok(windows_files::actual_entry_name(parent, name)?.unwrap_or_else(|| name.to_os_string()))
}
