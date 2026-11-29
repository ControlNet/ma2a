//! Windows-specific download publication: no-clobber first, binding replacement to a verified
//! destination handle so a late 8.3 alias never overwrites an unleased or reserved entry.

use std::{
    ffi::{OsStr, OsString},
    io,
    os::windows::fs::MetadataExt as _,
};

use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;

use super::super::{Helpers, Lease, NoClobber, lease, place, same_lease_key};
use crate::windows_files::{self, ReplaceError};

/// Bounded retries when a colliding entry disappears or changes between attempts.
const ATTEMPTS: usize = 4;

fn is_reserved_entry(name: &OsStr) -> bool {
    place::is_private_directory(name) || crate::files::is_windows_reserved(&name.to_string_lossy())
}

fn reserved_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "`{}` is reserved for MA2A downloads; choose another name",
            place::PRIVATE_DIRECTORY
        ),
    )
}

fn validate_entry(resolved: &OsStr, lease: &Lease) -> io::Result<()> {
    if is_reserved_entry(resolved) {
        return Err(reserved_error());
    }
    if !same_lease_key(resolved, lease.key()) {
        return Err(lease::in_progress());
    }
    Ok(())
}

/// Publishes `part` to `name` in `helpers.parent.0`.
///
/// Always tries a no-clobber rename first. On collision (`AlreadyExists` or `PermissionDenied`):
/// - When `replace` is false, inspects `actual_entry_name` directly, retrying on disappearance for
///   `AlreadyExists`, refusing reserved or unleased names, and returning `AlreadyExists` for a
///   matching existing entry.
/// - When `replace` is true, binds replacement to the verified destination handle via
///   [`windows_files::replace_verified`], displacing that handle into `helpers.directory` before
///   publishing `part` with a no-clobber rename.
pub(in crate::client::resume) fn publish(
    (helpers, lease): (&Helpers, &Lease),
    (part, name): (&OsStr, &OsStr),
    replace: bool,
) -> io::Result<(NoClobber, OsString)> {
    let parent_path = helpers.parent.0.path();
    let mut last_error = None;
    for _ in 0..ATTEMPTS {
        match helpers
            .directory
            .rename_no_clobber(part, (&helpers.parent.0, name))
        {
            Ok(moved) => return Ok((moved, name.to_os_string())),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
                ) =>
            {
                if !replace {
                    let Some(resolved) = windows_files::actual_entry_name(parent_path, name)?
                    else {
                        if error.kind() == io::ErrorKind::PermissionDenied {
                            return Err(error);
                        }
                        last_error = Some(error);
                        continue;
                    };
                    validate_entry(&resolved, lease)?;
                    return Err(io::Error::from(io::ErrorKind::AlreadyExists));
                }
                let replaced = windows_files::replace_verified(
                    (parent_path, name),
                    |resolved, metadata| {
                        validate_entry(resolved, lease)?;
                        if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
                            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
                        }
                        Ok(())
                    },
                    (
                        |_resolved| {
                            #[cfg(test)]
                            test_hooks::run_after_validation(parent_path);
                            windows_files::unique_backup_path(
                                helpers.directory.path(),
                                ".ma2a-replace-",
                            )
                        },
                        |resolved| {
                            #[cfg(test)]
                            test_hooks::run_after_target_moved(parent_path);
                            helpers
                                .directory
                                .rename_no_clobber(part, (&helpers.parent.0, resolved))
                                .map(|_| ())
                        },
                    ),
                )
                .map_err(ReplaceError::into_error)?;
                if let Some(resolved) = replaced {
                    return Ok((NoClobber::Moved, resolved));
                }
                if error.kind() == io::ErrorKind::PermissionDenied
                    && windows_files::actual_entry_name(parent_path, name)?.is_none()
                {
                    return Err(error);
                }
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
}

#[cfg(test)]
impl super::super::Partial {
    pub(crate) async fn finish_with_before_publish_hook(
        self,
        replace: bool,
        before_publish: impl FnOnce() + Send + 'static,
    ) -> io::Result<()> {
        self.finish_with_hook((replace, false), before_publish)
            .await
    }
}

#[cfg(test)]
pub(in crate::client::resume) mod test_hooks {
    use std::{
        collections::HashMap,
        path::{Path, PathBuf},
        sync::{Mutex, OnceLock},
    };

    type Hook = Box<dyn FnOnce() + Send>;
    static AFTER_VALIDATION: OnceLock<Mutex<HashMap<PathBuf, Hook>>> = OnceLock::new();
    static AFTER_TARGET_MOVED: OnceLock<Mutex<HashMap<PathBuf, Hook>>> = OnceLock::new();

    fn map(
        slot: &'static OnceLock<Mutex<HashMap<PathBuf, Hook>>>,
    ) -> &'static Mutex<HashMap<PathBuf, Hook>> {
        slot.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(in crate::client::resume) struct Guard {
        slot: &'static OnceLock<Mutex<HashMap<PathBuf, Hook>>>,
        directory: PathBuf,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            map(self.slot)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.directory);
        }
    }

    fn install(
        slot: &'static OnceLock<Mutex<HashMap<PathBuf, Hook>>>,
        directory: &Path,
        hook: impl FnOnce() + Send + 'static,
    ) -> Guard {
        map(slot)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(directory.to_path_buf(), Box::new(hook));
        Guard {
            slot,
            directory: directory.to_path_buf(),
        }
    }

    fn run(slot: &'static OnceLock<Mutex<HashMap<PathBuf, Hook>>>, directory: &Path) {
        let hook = map(slot)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(directory);
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(in crate::client::resume) fn on_after_validation(
        directory: &Path,
        hook: impl FnOnce() + Send + 'static,
    ) -> Guard {
        install(&AFTER_VALIDATION, directory, hook)
    }

    pub(super) fn run_after_validation(directory: &Path) {
        run(&AFTER_VALIDATION, directory);
    }

    pub(in crate::client::resume) fn on_after_target_moved(
        directory: &Path,
        hook: impl FnOnce() + Send + 'static,
    ) -> Guard {
        install(&AFTER_TARGET_MOVED, directory, hook)
    }

    pub(super) fn run_after_target_moved(directory: &Path) {
        run(&AFTER_TARGET_MOVED, directory);
    }
}
