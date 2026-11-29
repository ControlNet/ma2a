#![allow(unsafe_code, reason = "audited Windows file-handle FFI boundary")]
//! What Windows reveals only through a handle: which file it is and where it is,
//! and a directory whose protected ACL is in place from the moment it exists.

use std::{
    ffi::{OsStr, OsString, c_void},
    fs::File,
    io,
    os::windows::{
        ffi::{OsStrExt as _, OsStringExt as _},
        io::{AsRawHandle as _, FromRawHandle as _},
    },
    path::{Path, PathBuf},
    ptr,
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, ERROR_PATH_NOT_FOUND, GENERIC_WRITE,
        INVALID_HANDLE_VALUE, LocalFree,
    },
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW,
        FILE_ATTRIBUTE_NORMAL, FILE_DISPOSITION_INFO, FILE_ID_INFO, FILE_NAME_NORMALIZED,
        FileDispositionInfo, FileIdInfo, FindClose, FindFirstFileW, GetFileInformationByHandle,
        GetFileInformationByHandleEx, GetFinalPathNameByHandleW, GetFullPathNameW,
        SetFileInformationByHandle, WIN32_FIND_DATAW,
    },
};

/// Which file a handle refers to: its volume's serial number and its 128-bit file identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId(u64, u128);

/// Returns the identity of the file `file` refers to, using 128-bit IDs (safe on `ReFS` and NTFS).
///
/// # Errors
/// Returns the operating system's error, or `Unsupported` when a legacy volume reports an
/// invalid sentinel identifier.
pub fn file_id(file: &File) -> io::Result<FileId> {
    let mut info = FILE_ID_INFO::default();
    let size = u32::try_from(size_of::<FILE_ID_INFO>()).unwrap_or(u32::MAX);
    // SAFETY: [Category 8 - FFI boundary] the handle is live for the borrow of `file`, and
    // `info` is valid writable storage of `size` bytes matching `FileIdInfo`.
    let read = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast::<c_void>(),
            size,
        )
    };
    if read != 0 {
        return Ok(FileId(
            info.VolumeSerialNumber,
            u128::from_le_bytes(info.FileId.Identifier),
        ));
    }
    let mut legacy = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: [Category 8 - FFI boundary] the handle is live for the borrow of `file`, and
    // `legacy` is a valid, writable structure of the expected type.
    let read = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut legacy) };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = (u64::from(legacy.nFileIndexHigh) << 32) | u64::from(legacy.nFileIndexLow);
    if index == u64::MAX {
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }
    Ok(FileId(
        u64::from(legacy.dwVolumeSerialNumber),
        u128::from(index),
    ))
}

/// Returns how many directory entries (hard links) currently name the file `file` refers to.
///
/// # Errors
/// Returns the operating system's error.
pub(crate) fn link_count(file: &File) -> io::Result<u32> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: [Category 8 - FFI boundary] the handle is live for the borrow of `file`, and
    // `info` is a valid, writable structure of the expected type.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.nNumberOfLinks)
}

/// Marks the file or empty directory referred to by `file` for deletion when its handle closes.
///
/// The handle must have been opened with `DELETE` access.
///
/// # Errors
/// Returns the operating system's error (for example `DirectoryNotEmpty` for a non-empty
/// directory).
pub(crate) fn mark_delete_on_close(file: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    let size = u32::try_from(size_of::<FILE_DISPOSITION_INFO>()).unwrap_or(u32::MAX);
    // SAFETY: [Category 8 - FFI boundary] the handle is live for the borrow of `file`, and
    // `info` is a valid, readable structure of `size` bytes matching `FileDispositionInfo`.
    let set = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast::<c_void>(),
            size,
        )
    };
    if set == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Returns the path `file` is reachable at now, with every link and junction resolved.
///
/// # Errors
/// Returns the operating system's error.
pub fn final_path(file: &File) -> io::Result<PathBuf> {
    let mut buffer = vec![0_u16; 512];
    loop {
        let capacity = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
        // SAFETY: [Category 8 - FFI boundary] the handle is live for the borrow of `file`,
        // and `buffer` is writable for `capacity` UTF-16 units.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                capacity,
                FILE_NAME_NORMALIZED,
            )
        };
        let length = usize::try_from(length).unwrap_or(usize::MAX);
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        // A result longer than the buffer is the size it needs, terminator included.
        if length < buffer.len() {
            buffer.truncate(length);
            return Ok(OsString::from_wide(&buffer).into());
        }
        let grown = length.max(buffer.len().saturating_add(1));
        if grown > 65_536 {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        buffer.resize(grown, 0);
    }
}

mod pin;
mod verbatim;

pub(crate) use pin::pin;
pub use pin::{pin_directory, pin_private_directory};
use verbatim::{is_verbatim_or_device, wrap_verbatim};

/// Returns the stored directory entry name matching `name` in `directory` (resolving an 8.3
/// short alias or case variant to the entry's actual name), or `None` when absent.
///
/// # Errors
/// Returns the operating system's error, or [`io::ErrorKind::InvalidInput`] for an invalid path.
pub fn actual_entry_name(directory: &Path, name: &OsStr) -> io::Result<Option<OsString>> {
    if name
        .as_encoded_bytes()
        .iter()
        .any(|&b| matches!(b, b'*' | b'?'))
    {
        return Ok(None);
    }
    let wide = verbatim_wide(&directory.join(name))?;
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: [Category 8 - FFI boundary] `wide` is a live NUL-terminated UTF-16 path and `data`
    // is valid writable storage of `WIN32_FIND_DATAW`.
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &raw mut data) };
    if handle == INVALID_HANDLE_VALUE {
        let error = io::Error::last_os_error();
        return match error
            .raw_os_error()
            .and_then(|code| u32::try_from(code).ok())
        {
            Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_NO_MORE_FILES) => Ok(None),
            _ => Err(error),
        };
    }
    // SAFETY: [Category 8 - FFI boundary] `handle` was returned by FindFirstFileW above and is
    // closed exactly once.
    let _closed = unsafe { FindClose(handle) };
    let len = data
        .cFileName
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(data.cFileName.len());
    let slice = data.cFileName.get(..len).unwrap_or_default();
    Ok(Some(OsString::from_wide(slice)))
}

fn with_private_object<T>(
    path: &Path,
    ace_flags: &str,
    work: impl FnOnce(*const u16, &SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    let wide = verbatim_wide(path)?;
    let user = crate::windows_security::current_process_user_sid()?.to_sddl()?;
    let sddl = format!("D:P(A;{ace_flags};FA;;;{user})(A;{ace_flags};FA;;;SY)")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: [Category 8 - FFI boundary] `sddl` is a live NUL-terminated UTF-16 string and
    // `descriptor` is a valid out-pointer; the size out-pointer is optional.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            ptr::null_mut(),
        )
    };
    if converted == 0 {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(u32::MAX),
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let result = work(wide.as_ptr(), &attributes);
    // SAFETY: [Category 8 - FFI boundary] `descriptor` was allocated by the conversion above
    // with LocalAlloc and is freed exactly once, after its last use.
    let _freed = unsafe { LocalFree(descriptor) };
    result
}

/// Creates `path`, which must not exist yet, under a protected owner-and-SYSTEM ACL.
///
/// The explicit current-user SID replaces `OW` so elevated and non-elevated tokens of the same
/// account share access.
///
/// # Errors
/// Returns [`io::ErrorKind::AlreadyExists`] when anything already has that name,
/// [`io::ErrorKind::InvalidInput`] for embedded NUL characters, or another local error.
pub fn create_protected_dir(path: &Path) -> io::Result<()> {
    with_private_object(path, "OICI", |wide, attributes| {
        // SAFETY: [Category 8 - FFI boundary] `wide` is NUL-terminated UTF-16 and `attributes`
        // points at the live security descriptor converted for this call.
        if unsafe { CreateDirectoryW(wide, attributes) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    })
}

/// Creates a new regular file at `path` under a protected owner-and-SYSTEM ACL.
///
/// # Errors
/// Returns [`io::ErrorKind::AlreadyExists`] when anything already has that name,
/// [`io::ErrorKind::InvalidInput`] for embedded NUL characters, or another local error.
pub fn create_protected_file(path: &Path) -> io::Result<File> {
    with_private_object(path, "", |wide, attributes| {
        // SAFETY: [Category 8 - FFI boundary] `wide` is NUL-terminated UTF-16 and `attributes`
        // points at the live security descriptor converted for this call.
        let handle = unsafe {
            CreateFileW(
                wide,
                GENERIC_WRITE,
                0,
                attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: [Category 8 - FFI boundary] `handle` is an owned file handle returned by
            // CreateFileW above and is not shared with any other owner.
            Ok(unsafe { File::from_raw_handle(handle) })
        }
    })
}

/// Renames `from` to `to`, failing with [`io::ErrorKind::AlreadyExists`] instead of replacing
/// an existing file or directory.
///
/// # Errors
/// Returns the operating system's error.
pub fn rename_no_clobber(from: &Path, to: &Path) -> io::Result<()> {
    crate::files::rename_windows::no_clobber_io(from, to)
}

pub(crate) fn verbatim_wide(path: &Path) -> io::Result<Vec<u16>> {
    let mut wide = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if wide.is_empty() || wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is empty or contains an interior NUL character",
        ));
    }
    if is_verbatim_or_device(&wide) {
        wide.push(0);
        return Ok(wide);
    }
    wide.push(0);
    let mut buffer = vec![0_u16; wide.len().max(260) + 16];
    loop {
        let capacity = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
        // SAFETY: [Category 8 - FFI boundary] `wide` is NUL-terminated UTF-16 and `buffer` has
        // `capacity` writable UTF-16 code units.
        let length = unsafe {
            GetFullPathNameW(
                wide.as_ptr(),
                capacity,
                buffer.as_mut_ptr(),
                ptr::null_mut(),
            )
        };
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        let needed = usize::try_from(length).unwrap_or(usize::MAX);
        if needed < buffer.len() {
            buffer.truncate(needed);
            return Ok(wrap_verbatim(buffer));
        }
        if needed > 65_536 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        buffer.resize(needed, 0);
    }
}

#[cfg(test)]
#[path = "windows_files_tests.rs"]
mod tests;
