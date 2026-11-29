//! Bound Windows publication, rename, and removal helpers.

use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::fs::OpenOptionsExt as _,
    path::Path,
};

use ma2a_core::service::{FileKind, ServiceError};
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

fn backup_name() -> Result<String, ServiceError> {
    let mut nonce = [0_u8; 12];
    getrandom::fill(&mut nonce).map_err(|_| ServiceError::Internal)?;
    Ok(format!(".ma2a-write-{}.bak", crate::report::hex(&nonce)))
}

const fn check_rename_replace_kinds(source: Entry, dest: Entry) -> Result<(), ServiceError> {
    match (source.kind, dest.kind) {
        (FileKind::Directory, FileKind::Directory) => Err(ServiceError::AlreadyExists),
        (FileKind::Directory, _) => Err(ServiceError::NotADirectory),
        (_, FileKind::Directory) => Err(ServiceError::IsADirectory),
        _ => Ok(()),
    }
}

fn replace_with_mover(
    (to, destination): (&Directory, &str),
    validate: impl FnOnce(Entry) -> Result<(), ServiceError>,
    move_to: impl FnOnce(&str) -> Result<(), ServiceError>,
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

    let backup = backup_name()?;
    fs_error::map(rename_handle_no_clobber(&target, &to.at(&backup)))?;
    #[cfg(test)]
    crate::files::commit::test_hooks::run_after_target_moved(to.path());

    let restore_path = to.at(&resolved);
    match move_to(&resolved) {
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
        replace_with_mover((to, destination), validate, |target_resolved| {
            self.rename_no_clobber(from, (to, target_resolved))
        })
    }

    /// Renames a verified entry in `self` to `destination` in `to`, binding both source and
    /// replaced destination handles so late 8.3 alias changes cannot touch reserved entries.
    pub(crate) fn rename_verified(
        &self,
        (from, to, destination): (&str, &Self, &str),
        replace: bool,
    ) -> Result<(), ServiceError> {
        let source = match open_for_delete(&self.at(from)) {
            Ok(handle) => handle,
            Err(error) => {
                let _ = self.entry(from)?;
                return Err(fs_error::service_error(&error));
            }
        };
        let source_path = reject_reserved_handle(&source)?;
        let source_entry = Entry::from_metadata(&fs_error::map(source.metadata())?);
        let source_resolved = source_path
            .file_name()
            .and_then(|file| file.to_str())
            .ok_or(ServiceError::InvalidPath)?;

        if !replace {
            return match fs_error::map(rename_handle_no_clobber(&source, &to.at(destination))) {
                Ok(()) => Ok(()),
                Err(error @ (ServiceError::AlreadyExists | ServiceError::PermissionDenied)) => {
                    let existing = to.entry(destination)?;
                    Err(if existing.is_some() {
                        ServiceError::AlreadyExists
                    } else {
                        error
                    })
                }
                Err(error) => Err(error),
            };
        }

        let mut last_error = ServiceError::AlreadyExists;
        for _ in 0..4 {
            let error = match fs_error::map(rename_handle_no_clobber(&source, &to.at(destination)))
            {
                Ok(()) => return Ok(()),
                Err(error @ (ServiceError::AlreadyExists | ServiceError::PermissionDenied)) => {
                    error
                }
                Err(error) => return Err(error),
            };
            last_error = error;
            if self.path() == to.path()
                && let Some((_, dest_resolved)) = to.entry_resolved(destination)?
                && dest_resolved == source_resolved
            {
                return Ok(());
            }
            if replace_with_mover(
                (to, destination),
                |dest_entry| check_rename_replace_kinds(source_entry, dest_entry),
                |target_resolved| {
                    fs_error::map(rename_handle_no_clobber(&source, &to.at(target_resolved)))
                },
            )? {
                return Ok(());
            }
            if error == ServiceError::PermissionDenied && to.entry(destination)?.is_none() {
                return Err(ServiceError::PermissionDenied);
            }
        }
        Err(last_error)
    }

    /// Removes an empty, non-reparse, non-reserved directory via its verified delete handle.
    pub(crate) fn remove_verified_dir(&self, name: &str) -> Result<(), ServiceError> {
        self.remove_verified(name, true)
    }

    /// Removes a non-directory (or reparse-point) non-reserved entry via its verified delete handle.
    pub(crate) fn remove_verified_entry(&self, name: &str) -> Result<(), ServiceError> {
        self.remove_verified(name, false)
    }

    fn remove_verified(&self, name: &str, expect_directory: bool) -> Result<(), ServiceError> {
        let handle = match open_for_delete(&self.at(name)) {
            Ok(handle) => handle,
            Err(error) => {
                let _ = self.entry(name)?;
                return Err(fs_error::service_error(&error));
            }
        };
        let _resolved = reject_reserved_handle(&handle)?;
        let entry = Entry::from_metadata(&fs_error::map(handle.metadata())?);
        if expect_directory {
            entry.require(FileKind::Directory)?;
        } else if entry.kind == FileKind::Directory {
            return Err(ServiceError::IsADirectory);
        }
        fs_error::map(crate::windows_files::mark_delete_on_close(&handle))
    }
}
