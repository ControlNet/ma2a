use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::fs::OpenOptionsExt as _,
    path::Path,
};

use windows_sys::Win32::{
    Security::{ACE_FLAGS, ACL, CONTAINER_INHERIT_ACE, OBJECT_INHERIT_ACE},
    Storage::FileSystem::{
        FILE_ALL_ACCESS, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, READ_CONTROL,
        WRITE_DAC, WRITE_OWNER,
    },
};

use super::{
    PathKind, check_type, windows_acl,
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
