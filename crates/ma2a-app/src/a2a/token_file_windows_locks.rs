//! Windows `.ma2a-a2a-locks` and `.ma2a-a2a-init` setup, pinning, and cleanup guards.

use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io,
    os::windows::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};

use ma2a_services::windows_files::{self, FileId};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use super::lease_name;
#[cfg(test)]
use super::test_hooks;
use crate::{
    AppError,
    a2a::token_file::{is_reserved, reserved_name_error, store_error},
};

const INIT_LOCK: &str = ".ma2a-a2a-init";
const LOCK_SETUP_ATTEMPTS: usize = 4;

/// Holds the lock directory pin and initialization lock across claim setup, removing any lock
/// directory or init-lock file this call created if the claim is refused before taking a lease.
pub(in crate::a2a::token_file) struct LocksGuard {
    locks: PathBuf,
    locks_pin: Option<File>,
    init_lock: Option<File>,
    created_locks_id: Option<FileId>,
    created_init: bool,
    keep: bool,
}

impl LocksGuard {
    pub(in crate::a2a::token_file) const fn keep_locks(&mut self) {
        self.keep = true;
    }

    pub(in crate::a2a::token_file) fn into_pin(mut self) -> io::Result<File> {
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
            if let Some(expected_id) = self.created_locks_id {
                let _removed = remove_verified_dir(&self.locks, expected_id);
            }
        }
    }
}

fn created_dir_id(path: &Path) -> io::Result<Option<FileId>> {
    let opened = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_dir() {
        return Ok(None);
    }
    windows_files::file_id(&file).map(Some)
}

fn remove_verified_dir(path: &Path, expected_id: FileId) -> io::Result<bool> {
    let opened = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !metadata.is_dir()
        || windows_files::file_id(&file)? != expected_id
    {
        return Ok(false);
    }
    windows_files::mark_delete_on_close(&file)?;
    drop(file);
    Ok(true)
}

pub(in crate::a2a::token_file) fn prepare_locks(
    parent: &Path,
    locks: &Path,
    name: &OsStr,
) -> Result<(LocksGuard, OsString), AppError> {
    if is_reserved(&lease_name(parent, name)?) {
        return Err(reserved_name_error());
    }
    if !ma2a_store::is_local_absolute(locks) {
        return Err(store_error(ma2a_store::StoreError::InvalidStateDirectory));
    }
    let mut last_not_found = None;
    for _ in 0..LOCK_SETUP_ATTEMPTS {
        let created_locks_id = match windows_files::create_protected_dir(locks) {
            Ok(()) => created_dir_id(locks)?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
            Err(error) => return Err(error.into()),
        };
        let mut guard = LocksGuard {
            locks: locks.to_path_buf(),
            locks_pin: None,
            init_lock: None,
            created_locks_id,
            created_init: false,
            keep: false,
        };
        #[cfg(test)]
        test_hooks::run(test_hooks::HookPoint::LocksCreated, locks);
        match windows_files::pin_private_directory(locks) {
            Ok(pin) => guard.locks_pin = Some(pin),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                #[cfg(test)]
                test_hooks::run(test_hooks::HookPoint::LocksPinNotFound, locks);
                guard.created_locks_id = None;
                last_not_found = Some(error);
                continue;
            }
            Err(error) => return Err(error.into()),
        }
        let (init_lock, created_init) = acquire_init_lock(locks)?;
        guard.init_lock = Some(init_lock);
        guard.created_init = created_init;
        let resolved = lease_name(parent, name)?;
        if is_reserved(&resolved) {
            return Err(reserved_name_error());
        }
        return Ok((guard, resolved));
    }
    Err(last_not_found
        .unwrap_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        .into())
}

fn acquire_init_lock(locks: &Path) -> io::Result<(File, bool)> {
    let path = locks.join(INIT_LOCK);
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    let mut last_not_found = None;
    for _ in 0..LOCK_SETUP_ATTEMPTS {
        let (file, created) = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(share)
            .open(&path)
        {
            Ok(file) => (file, true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                #[cfg(test)]
                test_hooks::run(test_hooks::HookPoint::InitLockExists, locks);
                match std::fs::OpenOptions::new()
                    .write(true)
                    .share_mode(share)
                    .open(&path)
                {
                    Ok(file) => (file, false),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        last_not_found = Some(error);
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        if let Err(error) = file.lock() {
            drop(file);
            if created {
                let _removed = std::fs::remove_file(&path);
            }
            return Err(error);
        }
        return Ok((file, created));
    }
    Err(last_not_found.unwrap_or_else(|| io::Error::from(io::ErrorKind::NotFound)))
}
