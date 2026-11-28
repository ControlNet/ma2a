use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::windows::{
        ffi::{OsStrExt as _, OsStringExt as _},
        fs::OpenOptionsExt as _,
    },
    path::{Component, Path, PathBuf, Prefix},
};

use windows_sys::Win32::{
    Security::{ACE_FLAGS, ACL, CONTAINER_INHERIT_ACE, OBJECT_INHERIT_ACE},
    Storage::FileSystem::{
        FILE_ALL_ACCESS, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, READ_CONTROL,
        WRITE_DAC, WRITE_OWNER,
    },
};

use super::{
    PathKind, check_type, create_new_private_dir, validate_private_path, windows_acl,
    windows_sid::{Sid, current_user, local_system},
};
use crate::StoreError;

/// Opens `path`, a file or a directory, itself rather than whatever a link there points at,
/// to read its security descriptor and, when `write`, to replace its owner and DACL.
pub(super) fn open(path: &Path, write: bool) -> io::Result<File> {
    let extra = if write { WRITE_DAC | WRITE_OWNER } else { 0 };
    OpenOptions::new()
        .access_mode(READ_CONTROL | extra)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub(super) fn check_bool(ok: i32) -> io::Result<()> {
    (ok != 0).then_some(()).ok_or_else(io::Error::last_os_error)
}

pub(super) fn status_result(status: u32) -> io::Result<()> {
    (status == 0)
        .then_some(())
        .ok_or_else(|| io::Error::from_raw_os_error(i32::try_from(status).unwrap_or(i32::MAX)))
}

pub(super) fn verbatim_wide(
    path: &Path,
    resolve_full: impl FnOnce(&[u16]) -> io::Result<Vec<u16>>,
) -> io::Result<Vec<u16>> {
    let mut wide = encode_wide_checked(path)?;
    if is_verbatim_or_device(&wide) {
        wide.push(0);
        return Ok(wide);
    }
    wide.push(0);
    let full = resolve_full(&wide)?;
    Ok(wrap_verbatim(full))
}

pub(super) fn verbatim_path(path: &Path) -> io::Result<PathBuf> {
    let wide = verbatim_wide(path, windows_acl::full_path_wide)?;
    let without_nul = wide.strip_suffix(&[0]).unwrap_or(&wide);
    Ok(OsString::from_wide(without_nul).into())
}

fn encode_wide_checked(path: &Path) -> io::Result<Vec<u16>> {
    let wide: Vec<u16> = OsStr::encode_wide(path.as_os_str()).collect();
    if wide.is_empty() || wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(wide)
}

fn is_verbatim_or_device(wide: &[u16]) -> bool {
    let b = u16::from;
    wide.starts_with(&[b(b'\\'), b(b'\\'), b(b'?'), b(b'\\')])
        || wide.starts_with(&[b(b'\\'), b(b'\\'), b(b'.'), b(b'\\')])
        || wide.starts_with(&[b(b'\\'), b(b'?'), b(b'?'), b(b'\\')])
}

pub(super) fn protect(file: &File, inherit: ACE_FLAGS) -> io::Result<()> {
    let (user, mut storage) = private_acl(inherit)?;
    windows_acl::apply_owner_and_dacl(file, &user, storage.as_mut_ptr().cast::<ACL>())
}

pub(super) fn private_acl(inherit: ACE_FLAGS) -> io::Result<(Sid, Vec<usize>)> {
    let (user, system) = (current_user()?, local_system()?);
    let rules = [
        (FILE_ALL_ACCESS, inherit, &user),
        (FILE_ALL_ACCESS, inherit, &system),
    ];
    // Running as SYSTEM, the two are one account, granted once.
    let count = if user.is(system.as_ptr()) { 1 } else { 2 };
    let storage = windows_acl::build_acl(rules.get(..count).unwrap_or_default())?;
    Ok((user, storage))
}

fn wrap_verbatim(full: Vec<u16>) -> Vec<u16> {
    if is_verbatim_or_device(&full) {
        let mut terminated = full;
        terminated.push(0);
        return terminated;
    }
    let b = u16::from;
    let unc = [b(b'\\'), b(b'\\')];
    let (prefix, suffix): (&[u16], &[u16]) = if full.starts_with(&unc) {
        (
            &[
                b(b'\\'),
                b(b'\\'),
                b(b'?'),
                b(b'\\'),
                b(b'U'),
                b(b'N'),
                b(b'C'),
                b(b'\\'),
            ],
            full.get(2..).unwrap_or_default(),
        )
    } else {
        (&[b(b'\\'), b(b'\\'), b(b'?'), b(b'\\')], &full)
    };
    let mut verbatim = Vec::with_capacity(prefix.len() + suffix.len() + 1);
    verbatim.extend_from_slice(prefix);
    verbatim.extend_from_slice(suffix);
    verbatim.push(0);
    verbatim
}

/// Walks missing components from the nearest existing ancestor down to `path`, creating each
/// directory atomically with the private DACL.
pub(super) fn create_private_dir(path: &Path, target: &'static str) -> Result<(), StoreError> {
    let mut missing = Vec::new();
    let mut cursor = Some(path);
    while let Some(level) = cursor {
        match fs::symlink_metadata(level) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(level);
                cursor = level.parent();
            }
            Err(error) => return Err(error.into()),
        }
    }
    for level in missing.into_iter().rev() {
        match create_new_private_dir(level) {
            Ok(()) => {}
            Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                validate_private_path(level, target, PathKind::Directory)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Checks the object itself through one handle, so a link put in its place is seen as a link.
pub(super) fn validate_private(
    path: &Path,
    target: &'static str,
    kind: PathKind,
) -> Result<(), StoreError> {
    let file = open(path, false)?;
    check_type(&file.metadata()?, target, kind)?;
    if !windows_acl::is_private(&file).unwrap_or(false) {
        return Err(StoreError::WindowsAcl {
            operation: "validation",
        });
    }
    Ok(())
}

/// Protects the object `path` names, after checking through the same handle that it is not a
/// link or another kind of object put there since the caller looked.
pub(super) fn apply_acl(
    path: &Path,
    target: &'static str,
    kind: PathKind,
) -> Result<(), StoreError> {
    let inherit = match kind {
        PathKind::Directory => CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE,
        PathKind::File => 0,
    };
    let failed = |_: io::Error| StoreError::WindowsAcl {
        operation: "application",
    };
    let file = open(path, true).map_err(failed)?;
    check_type(&file.metadata()?, target, kind)?;
    protect(&file, inherit).map_err(failed)
}

/// Only a drive letter names a local volume for certain: `\\?\GLOBALROOT\Device\Mup\…` and
/// other verbatim or device paths can reach a network share as well as a UNC path can. A drive
/// letter can be mapped to a network share too, and a directory link on a local drive can point
/// at one, so the nearest level that exists, with every link resolved, must be on a local drive
/// as well. A link counts as existing even when its target cannot be reached. Whatever cannot be
/// resolved, or read, counts as remote.
pub(super) fn is_remote(path: &Path) -> bool {
    if !is_on_local_drive(path) {
        return true;
    }
    for level in path.ancestors() {
        match fs::symlink_metadata(level) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return true,
            Ok(_) => return !fs::canonicalize(level).is_ok_and(|real| is_on_local_drive(&real)),
        }
    }
    true
}

/// Whether `path` starts with the letter of a drive that is not a network share.
fn is_on_local_drive(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix)) if matches!(
            prefix.kind(),
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)
                if !windows_acl::is_remote_drive(letter)
        )
    )
}
