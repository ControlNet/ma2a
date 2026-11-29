#![allow(unsafe_code, reason = "audited Windows no-clobber rename FFI boundary")]
//! Windows exposes an atomic no-clobber rename only through `MoveFileExW`.

use std::path::Path;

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

#[cfg(test)]
mod tests {
    use std::{fs, io, os::windows::ffi::OsStrExt as _, path::PathBuf};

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
}
