//! Bound Windows publication, rename, and removal helpers.

use std::{
    ffi::OsStr,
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
    files::{
        entry::Entry,
        rename_windows::{no_clobber_io, rename_handle_no_clobber},
        resolve::is_reserved_os_name,
    },
    fs_error,
    windows_files::{replace_verified, unique_backup_path},
};

fn open_for_delete(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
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
    move_to: impl FnOnce(&str) -> io::Result<()>,
) -> Result<bool, ServiceError> {
    let replaced = replace_verified(
        (to.path(), OsStr::new(destination)),
        |resolved, metadata| {
            if is_reserved_os_name(resolved) || resolved.to_str().is_none() {
                return Err(ServiceError::InvalidPath);
            }
            validate(Entry::from_metadata(metadata))
        },
        (
            |_resolved| {
                #[cfg(test)]
                crate::files::commit::test_hooks::run_after_validation(to.path());
                unique_backup_path(to.path(), ".ma2a-write-")
            },
            |resolved| {
                #[cfg(test)]
                crate::files::commit::test_hooks::run_after_target_moved(to.path());
                let resolved = resolved
                    .to_str()
                    .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
                move_to(resolved)
            },
        ),
    )
    .map_err(|error| error.map_io(|io_error| fs_error::service_error(&io_error)))?;
    Ok(replaced.is_some())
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
            no_clobber_io(&self.at(from), &to.at(target_resolved))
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
            if self.path() == to.path()
                && let Some((_, dest_resolved)) = to.entry_resolved(destination)?
                && dest_resolved == source_resolved
            {
                return Err(ServiceError::AlreadyExists);
            }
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
                |target_resolved| rename_handle_no_clobber(&source, &to.at(target_resolved)),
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

#[cfg(test)]
mod tests {
    use std::{fs, io};

    use ma2a_core::service::ServiceError;

    use super::{Directory, replace_with_mover};

    #[test]
    fn replace_with_mover_reports_permission_denied_before_restoring_target()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!("ma2a-f02-mover-{}", std::process::id()));
        let _stale = fs::remove_dir_all(&base);
        fs::create_dir_all(&base)?;
        let canon = fs::canonicalize(&base)?;
        let dst = canon.join("dst.txt");
        fs::write(&dst, b"original")?;

        let dir = Directory::open_root(&canon)?;
        let result = replace_with_mover(
            (&dir, "dst.txt"),
            |_| Ok(()),
            |_| Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        );
        drop(dir);

        let content = fs::read(&dst)?;
        let _cleanup = fs::remove_dir_all(&canon);
        assert_eq!(result, Err(ServiceError::PermissionDenied));
        assert_eq!(content, b"original");
        Ok(())
    }
}
