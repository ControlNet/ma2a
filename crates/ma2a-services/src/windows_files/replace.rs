//! Bound Windows file replacement: hold the colliding destination open without delete sharing,
//! validate its resolved identity, displace that handle to a backup path, and publish with a
//! no-clobber move so a late 8.3 alias swap can never overwrite an unverified entry.

use std::{
    ffi::{OsStr, OsString},
    fs::{File, Metadata, OpenOptions},
    io,
    os::windows::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use super::{actual_entry_name, final_path, mark_delete_on_close};
use crate::files::rename_windows::rename_handle_no_clobber;

/// Failure from [`replace_verified`]: either the caller's validation rejected the destination or
/// a Windows file operation failed.
#[non_exhaustive]
#[derive(Debug)]
pub enum ReplaceError<E> {
    /// The caller's validation callback rejected the colliding destination entry.
    Rejected(E),
    /// A Windows file operation failed.
    Io(io::Error),
}

impl<E> ReplaceError<E> {
    /// Converts either a validation rejection or an I/O failure into `E` using `map_io`.
    pub fn map_io(self, map_io: impl FnOnce(io::Error) -> E) -> E {
        match self {
            Self::Rejected(error) => error,
            Self::Io(error) => map_io(error),
        }
    }
}

impl<E: From<io::Error>> ReplaceError<E> {
    /// Converts either a validation rejection or an I/O failure into `E`.
    pub fn into_error(self) -> E {
        self.map_io(E::from)
    }
}

/// Returns a unique temporary backup path `<prefix><24-hex>.bak` inside `directory`.
///
/// # Errors
/// Returns an I/O error when operating-system randomness is unavailable.
pub fn unique_backup_path(directory: &Path, prefix: &str) -> io::Result<PathBuf> {
    let mut nonce = [0_u8; 12];
    getrandom::fill(&mut nonce).map_err(|_| io::Error::other("randomness unavailable"))?;
    Ok(directory.join(format!("{prefix}{}.bak", crate::report::hex(&nonce))))
}

pub(crate) fn open_for_delete(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn open_attributes(path: &Path) -> io::Result<Option<File>> {
    match OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn final_file_name(handle: &File) -> io::Result<OsString> {
    final_path(handle)?
        .file_name()
        .map(OsStr::to_os_string)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))
}

fn restore_or_discard(target: File, restore_path: &Path) {
    if rename_handle_no_clobber(&target, restore_path).is_err() {
        let _marked = mark_delete_on_close(&target);
    }
    drop(target);
}

/// Replaces an existing verified entry at `name` in `parent` without an unbound rename.
///
/// Opens `parent.join(name)` with `DELETE | FILE_READ_ATTRIBUTES` without delete sharing and
/// without following reparse points, resolves its on-disk name via [`final_path`], validates it
/// with `validate`, rejects read-only targets, obtains a backup path from `backup` while the
/// target handle is still pinned, moves the verified handle aside via `FileRenameInfo`, and runs
/// `publish` with the resolved name so a no-clobber move claims the freed slot.
///
/// Returns `Ok(Some(resolved))` when replaced, or `Ok(None)` when the destination disappeared or
/// changed before publication so the caller should retry its no-clobber claim.
///
/// # Errors
/// Returns [`ReplaceError::Rejected`] when `validate` refuses the destination, or
/// [`ReplaceError::Io`] when opening, displacing, or publishing fails.
pub fn replace_verified<E>(
    (parent, name): (&Path, &OsStr),
    validate: impl FnOnce(&OsStr, &Metadata) -> Result<(), E>,
    (backup, publish): (
        impl FnOnce(&OsStr) -> io::Result<PathBuf>,
        impl FnOnce(&OsStr) -> io::Result<()>,
    ),
) -> Result<Option<OsString>, ReplaceError<E>> {
    let path = parent.join(name);
    let target = match open_for_delete(&path) {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(open_error) => {
            if let Ok(found) = open_attributes(&path) {
                let Some(handle) = found else {
                    return Ok(None);
                };
                let resolved = final_file_name(&handle).map_err(ReplaceError::Io)?;
                let metadata = handle.metadata().map_err(ReplaceError::Io)?;
                validate(&resolved, &metadata).map_err(ReplaceError::Rejected)?;
            }
            return Err(ReplaceError::Io(open_error));
        }
    };
    let resolved = final_file_name(&target).map_err(ReplaceError::Io)?;
    let metadata = target.metadata().map_err(ReplaceError::Io)?;
    validate(&resolved, &metadata).map_err(ReplaceError::Rejected)?;
    if metadata.permissions().readonly() {
        return Err(ReplaceError::Io(io::Error::from(
            io::ErrorKind::PermissionDenied,
        )));
    }
    let backup_path = backup(&resolved).map_err(ReplaceError::Io)?;
    rename_handle_no_clobber(&target, &backup_path).map_err(ReplaceError::Io)?;
    let restore_path = parent.join(&resolved);
    match publish(&resolved) {
        Ok(()) => {
            let _marked = mark_delete_on_close(&target);
            drop(target);
            Ok(Some(resolved))
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
            ) =>
        {
            let existing = (error.kind() == io::ErrorKind::PermissionDenied)
                .then(|| actual_entry_name(parent, &resolved))
                .transpose();
            restore_or_discard(target, &restore_path);
            match existing {
                Ok(Some(None)) => Err(ReplaceError::Io(error)),
                Err(lookup_error) => Err(ReplaceError::Io(lookup_error)),
                Ok(None | Some(Some(_))) => Ok(None),
            }
        }
        Err(error) => {
            restore_or_discard(target, &restore_path);
            Err(ReplaceError::Io(error))
        }
    }
}
