//! Directory pinning helpers on Windows: holding a directory open to list it without delete
//! sharing prevents renaming or removing it or any ancestor while the handle lives.

use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::Path,
};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
};

/// Opens the directory `path` with `flags` and holds it so that neither it nor a directory above
/// it can be renamed or removed while the handle lives.
///
/// A handle with attribute access alone takes no part in sharing checks, so the directory is
/// opened to list it as well, and without sharing deletion.
pub(crate) fn pin(path: &Path, flags: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | flags)
        .open(path)
}

/// Opens the directory `path` itself, never a link or junction there, and holds it so it can be
/// neither renamed nor removed while the handle lives.
///
/// # Errors
/// Returns the operating system's error, or `PermissionDenied` when `path` is a reparse point or
/// not a directory, or when anyone but this account, SYSTEM, and the Administrators group may
/// use it.
pub fn pin_private_directory(path: &Path) -> io::Result<File> {
    let handle = pin(path, FILE_FLAG_OPEN_REPARSE_POINT)?;
    let metadata = handle.metadata()?;
    let linked = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    let sddl = crate::windows_acl::owner_and_dacl(&handle)?;
    if linked
        || !metadata.is_dir()
        || !crate::sddl::is_private(&sddl, crate::windows_acl::current_user_matcher()?)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(handle)
}
