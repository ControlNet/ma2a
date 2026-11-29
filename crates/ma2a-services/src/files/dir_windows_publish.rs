//! Bound Windows replacement helpers that keep the verified target pinned across replacement.

use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::fs::OpenOptionsExt as _,
    path::Path,
};

use ma2a_core::service::ServiceError;
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use super::{Directory, reject_reserved_handle};
use crate::{
    files::{entry::Entry, rename_windows::rename_handle_no_clobber},
    fs_error,
};

fn open_for_delete(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn restore_or_discard(target: File, restore_path: &Path) {
    if rename_handle_no_clobber(&target, restore_path).is_err() {
        let _marked = crate::windows_files::mark_delete_on_close(&target);
    }
    drop(target);
}

impl Directory {
    /// Replaces an existing verified entry at `destination` in `to` with `from` in `self`.
    ///
    /// Holds the destination open without delete sharing while validating it, moves that verified
    /// handle aside to a temporary sibling, and publishes `from` with a no-clobber rename so a
    /// name change after validation can never overwrite a different or reserved entry.
    ///
    /// Returns `Ok(true)` when replaced and `Ok(false)` when the destination disappeared or
    /// changed before publication so the caller should retry its no-clobber claim.
    pub(crate) fn replace_verified(
        &self,
        (from, to, destination): (&str, &Self, &str),
        validate: impl FnOnce(Entry) -> Result<(), ServiceError>,
    ) -> Result<bool, ServiceError> {
        let target = match open_for_delete(&to.at(destination)) {
            Ok(handle) => handle,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                let Some((entry, _)) = to.entry_resolved(destination)? else {
                    return Ok(false);
                };
                validate(entry)?;
                return Err(fs_error::service_error(&error));
            }
        };
        let resolved_path = reject_reserved_handle(&target)?;
        let entry = Entry::from_metadata(&fs_error::map(target.metadata())?);
        validate(entry)?;
        if entry.read_only {
            return Err(ServiceError::PermissionDenied);
        }
        let resolved = resolved_path
            .file_name()
            .and_then(|file| file.to_str())
            .ok_or(ServiceError::InvalidPath)?
            .to_owned();
        #[cfg(test)]
        crate::files::commit::test_hooks::run_after_validation(to.path());

        // Renaming an entry onto itself (including a case-only rename) moves the verified handle
        // directly instead of moving it aside to a backup sibling.
        if self.path() == to.path() && from == resolved {
            if resolved != destination {
                fs_error::map(rename_handle_no_clobber(&target, &to.at(destination)))?;
            }
            return Ok(true);
        }

        let mut nonce = [0_u8; 12];
        getrandom::fill(&mut nonce).map_err(|_| ServiceError::Internal)?;
        let backup = format!(".ma2a-write-{}.bak", crate::report::hex(&nonce));
        fs_error::map(rename_handle_no_clobber(&target, &to.at(&backup)))?;
        #[cfg(test)]
        crate::files::commit::test_hooks::run_after_target_moved(to.path());

        let restore_path = to.at(&resolved);
        match self.rename_no_clobber(from, (to, &resolved)) {
            Ok(()) => {
                let _marked = crate::windows_files::mark_delete_on_close(&target);
                drop(target);
                Ok(true)
            }
            Err(error @ (ServiceError::AlreadyExists | ServiceError::PermissionDenied)) => {
                restore_or_discard(target, &restore_path);
                if error == ServiceError::PermissionDenied && to.entry(destination)?.is_none() {
                    return Err(ServiceError::PermissionDenied);
                }
                Ok(false)
            }
            Err(error) => {
                restore_or_discard(target, &restore_path);
                Err(error)
            }
        }
    }
}
