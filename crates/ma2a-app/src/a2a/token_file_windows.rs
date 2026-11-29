//! Windows-specific staging and publication pinning for the adapter's token file.

use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use ma2a_services::windows_files;

use super::STAGING_ATTEMPTS;
use crate::AppError;

#[path = "token_file_windows_locks.rs"]
mod locks;
#[cfg(test)]
#[path = "token_file_windows_hooks.rs"]
pub(super) mod test_hooks;

pub(super) use locks::prepare_locks;

const PUBLISH_ATTEMPTS: usize = 4;

/// A pinned Windows staging directory whose private ACL was verified before any token file is
/// created inside it, keeping both the parent and staging directories unmovable until removed.
pub(super) struct Stage {
    _parent_pin: File,
    parent: PathBuf,
    name: OsString,
    staging: PathBuf,
    staging_pin: Option<File>,
}

impl Stage {
    /// Creates and pins a fresh private staging directory under `parent` using the first free
    /// name in `names`.
    pub(super) fn create(
        (parent_pin, parent): (File, &Path),
        name: &OsStr,
        names: impl IntoIterator<Item = String>,
    ) -> Result<Self, AppError> {
        for candidate in names.into_iter().take(STAGING_ATTEMPTS) {
            let staging = parent.join(candidate);
            match windows_files::create_protected_dir(&staging) {
                Ok(()) => {
                    // A directory another account swapped in meanwhile is not private, and is left alone.
                    let staging_pin = windows_files::pin_private_directory(&staging)?;
                    return Ok(Self {
                        _parent_pin: parent_pin,
                        parent: parent.to_path_buf(),
                        name: name.to_os_string(),
                        staging,
                        staging_pin: Some(staging_pin),
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        Err(io::Error::other("no free staging name").into())
    }

    #[cfg(test)]
    pub(super) fn pin_existing(
        (parent_pin, parent): (File, &Path),
        staging: PathBuf,
        name: &OsStr,
    ) -> Result<Self, AppError> {
        let staging_pin = windows_files::pin_private_directory(&staging)?;
        Ok(Self {
            _parent_pin: parent_pin,
            parent: parent.to_path_buf(),
            name: name.to_os_string(),
            staging,
            staging_pin: Some(staging_pin),
        })
    }

    #[cfg(test)]
    pub(super) fn path(&self) -> &Path {
        &self.staging
    }

    pub(super) fn staged(&self) -> PathBuf {
        self.staging.join("token")
    }

    /// Creates the staged token file with a protected ACL in the creation call, writes `token`,
    /// syncs, closes the handle, and publishes it while keeping the staging directory pinned.
    pub(super) fn publish(self, token: &str) -> Result<(), AppError> {
        let staged = self.staged();
        let mut file = windows_files::create_protected_file(&staged)?;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        // The file is opened without sharing, so it must close before rename; `self.staging_pin`
        // keeps the staging directory unmovable across the rename.
        drop(file);
        publish_file(&staged, &self.parent, &self.name)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _removed = std::fs::remove_file(self.staged());
        // The pin refuses removal too, so it drops just before the directory is removed.
        drop(self.staging_pin.take());
        let _removed = std::fs::remove_dir(&self.staging);
    }
}

pub(super) fn write_staged(
    parent: (File, &Path),
    (name, token): (&OsStr, &str),
    names: impl IntoIterator<Item = String>,
) -> Result<(), AppError> {
    Stage::create(parent, name, names)?.publish(token)
}

fn validate_replacement(
    name: &OsStr,
    resolved: &OsStr,
    metadata: &std::fs::Metadata,
) -> Result<(), AppError> {
    use std::os::windows::fs::MetadataExt as _;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;

    if super::is_reserved(resolved) {
        return Err(super::reserved_name_error());
    }
    if !windows_files::eq_ignore_case(resolved, name) {
        return Err(AppError::Usage(
            "another entry now uses this token file's short name; give this adapter its full --token-file name",
        ));
    }
    if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
    }
    Ok(())
}

fn publish_file(staged: &Path, parent: &Path, name: &OsStr) -> Result<(), AppError> {
    let destination = parent.join(name);
    let mut last_error = None;
    for _ in 0..PUBLISH_ATTEMPTS {
        match windows_files::rename_no_clobber(staged, &destination) {
            Ok(()) => return Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
                ) =>
            {
                let replaced = windows_files::replace_verified(
                    (parent, name),
                    |resolved, metadata| validate_replacement(name, resolved, metadata),
                    (
                        |_| {
                            #[cfg(test)]
                            test_hooks::run(test_hooks::HookPoint::PublishValidated, parent);
                            windows_files::unique_backup_path(parent, ".ma2a-a2a-replace-")
                        },
                        |resolved| {
                            #[cfg(test)]
                            test_hooks::run(test_hooks::HookPoint::TargetMoved, parent);
                            windows_files::rename_no_clobber(staged, &parent.join(resolved))
                        },
                    ),
                )
                .map_err(windows_files::ReplaceError::into_error)?;
                if replaced.is_some() {
                    return Ok(());
                }
                if error.kind() == io::ErrorKind::PermissionDenied
                    && windows_files::actual_entry_name(parent, name)?.is_none()
                {
                    return Err(error.into());
                }
                last_error = Some(error);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(last_error
        .unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists))
        .into())
}

pub(super) fn lease_name(parent: &Path, name: &OsStr) -> io::Result<OsString> {
    Ok(windows_files::actual_entry_name(parent, name)?.unwrap_or_else(|| name.to_os_string()))
}
