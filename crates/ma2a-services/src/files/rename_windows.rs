#![allow(unsafe_code, reason = "audited Windows no-clobber rename FFI boundary")]
//! Windows exposes atomic no-clobber renames through `MoveFileExW` and `FileRenameInfo`.

use std::{fs::File, io, path::Path};

use ma2a_core::service::ServiceError;

/// Renames `from` to `to`, failing with `already_exists` instead of replacing `to`.
pub(crate) fn no_clobber(from: &Path, to: &Path) -> Result<(), ServiceError> {
    no_clobber_io(from, to).map_err(|error| crate::fs_error::service_error(&error))
}

/// Renames `from` to `to`, failing with [`std::io::ErrorKind::AlreadyExists`] instead of
/// replacing `to`.
pub(crate) fn no_clobber_io(from: &Path, to: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let (from, to) = (
        crate::windows_files::verbatim_wide(from)?,
        crate::windows_files::verbatim_wide(to)?,
    );
    // SAFETY: both buffers are NUL-terminated UTF-16 strings that outlive the call, and flag 0
    // requests a plain move that fails when the destination exists.
    let moved = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) };
    if moved == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Renames the open file or directory referred to by `handle` to `destination`, failing with
/// [`io::ErrorKind::AlreadyExists`] instead of replacing an existing entry.
///
/// `handle` must have been opened with `DELETE` access.
pub(crate) fn rename_handle_no_clobber(handle: &File, destination: &Path) -> io::Result<()> {
    use std::{ffi::c_void, mem::offset_of, os::windows::io::AsRawHandle as _, ptr};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_RENAME_INFO, FILE_RENAME_INFO_0, FileRenameInfo, SetFileInformationByHandle,
    };

    const {
        assert!(align_of::<u64>() >= align_of::<FILE_RENAME_INFO>());
        assert!(offset_of!(FILE_RENAME_INFO, FileName).is_multiple_of(size_of::<u16>()));
    };
    let wide = crate::windows_files::verbatim_wide(destination)?;
    let name_units = wide.len().saturating_sub(1);
    let name_bytes = u32::try_from(
        name_units
            .checked_mul(2)
            .ok_or(io::ErrorKind::InvalidInput)?,
    )
    .map_err(|_| io::ErrorKind::InvalidInput)?;
    let header_bytes = offset_of!(FILE_RENAME_INFO, FileName);
    let total_bytes = header_bytes
        .checked_add(
            wide.len()
                .checked_mul(2)
                .ok_or(io::ErrorKind::InvalidInput)?,
        )
        .ok_or(io::ErrorKind::InvalidInput)?;
    let total_u32 = u32::try_from(total_bytes).map_err(|_| io::ErrorKind::InvalidInput)?;
    let header = FILE_RENAME_INFO {
        Anonymous: FILE_RENAME_INFO_0 {
            ReplaceIfExists: false,
        },
        RootDirectory: ptr::null_mut(),
        FileNameLength: name_bytes,
        FileName: [0],
    };
    let mut buffer = vec![0_u64; total_bytes.div_ceil(size_of::<u64>())];
    // SAFETY: [Category 8 - FFI boundary] `buffer` has `u64` alignment (>= `FILE_RENAME_INFO`)
    // and spans at least `size_of::<FILE_RENAME_INFO>()` writable bytes.
    unsafe {
        ptr::write(buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>(), header);
    }
    let name_offset = header_bytes / size_of::<u16>();
    // SAFETY: [Category 8 - FFI boundary] `name_offset` lies within `buffer`'s allocation.
    let name_dst = unsafe { buffer.as_mut_ptr().cast::<u16>().add(name_offset) };
    // SAFETY: [Category 8 - FFI boundary] `wide` and `name_dst` are non-overlapping and
    // `name_dst` has room for `wide.len()` `u16` values.
    unsafe {
        ptr::copy_nonoverlapping(wide.as_ptr(), name_dst, wide.len());
    }
    // SAFETY: [Category 8 - FFI boundary] `handle` is live for the borrow of `handle` and
    // `buffer` holds a valid `FILE_RENAME_INFO` of `total_u32` bytes matching `FileRenameInfo`.
    let set = unsafe {
        SetFileInformationByHandle(
            handle.as_raw_handle(),
            FileRenameInfo,
            buffer.as_ptr().cast::<c_void>(),
            total_u32,
        )
    };
    if set == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, OpenOptions},
        io,
        os::windows::{ffi::OsStrExt as _, fs::OpenOptionsExt as _},
        path::PathBuf,
    };

    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };

    use super::rename_handle_no_clobber;
    use crate::windows_files::rename_no_clobber;

    struct Cleanup(PathBuf);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _cleanup = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn rename_no_clobber_accepts_non_verbatim_paths_crossing_legacy_limit()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!("ma2a-rename-long-{}", std::process::id()));
        if let Ok(canon) = fs::canonicalize(&base) {
            let _stale = fs::remove_dir_all(&canon);
        }
        let _stale = fs::remove_dir_all(&base);
        fs::create_dir(&base)?;
        let canon_base = fs::canonicalize(&base)?;
        let _cleanup = Cleanup(canon_base);

        let base_len = base.as_os_str().encode_wide().count();
        let pad_len = 230_usize.saturating_sub(base_len).max(32);
        let parent = base.join("r".repeat(pad_len));
        fs::create_dir(&parent)?;
        let nested = parent.join("n".repeat(30));
        fs::create_dir(&nested)?;

        let from = nested.join("source.bin");
        let to = nested.join("destination.bin");
        assert!(from.as_os_str().encode_wide().count() > 260);
        assert!(to.as_os_str().encode_wide().count() > 260);

        fs::write(&from, b"payload")?;
        rename_no_clobber(&from, &to)?;
        assert!(!from.exists());
        assert_eq!(fs::read(&to)?, b"payload");

        let second = nested.join("second.bin");
        fs::write(&second, b"other")?;
        let collision = rename_no_clobber(&second, &to);
        assert!(
            collision
                .as_ref()
                .is_err_and(|error| error.kind() == io::ErrorKind::AlreadyExists),
            "{collision:?}"
        );
        assert_eq!(fs::read(&to)?, b"payload");
        Ok(())
    }

    #[test]
    fn rename_handle_no_clobber_moves_open_handle_and_refuses_collisions()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!("ma2a-rename-handle-{}", std::process::id()));
        let _stale = fs::remove_dir_all(&base);
        fs::create_dir(&base)?;
        let canon = fs::canonicalize(&base)?;
        let _cleanup = Cleanup(canon.clone());

        let from = canon.join("source.bin");
        let moved = canon.join("moved.bin");
        let occupied = canon.join("occupied.bin");
        fs::write(&from, b"original")?;
        fs::write(&occupied, b"keep")?;

        let handle = OpenOptions::new()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&from)?;

        let collision = rename_handle_no_clobber(&handle, &occupied);
        assert!(
            collision
                .as_ref()
                .is_err_and(|error| error.kind() == io::ErrorKind::AlreadyExists),
            "{collision:?}"
        );
        assert_eq!(fs::read(&occupied)?, b"keep");

        rename_handle_no_clobber(&handle, &moved)?;
        drop(handle);
        assert!(!from.exists());
        assert_eq!(fs::read(&moved)?, b"original");
        Ok(())
    }
}
