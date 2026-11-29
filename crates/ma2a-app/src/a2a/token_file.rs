//! The adapter's token file: one adapter at a time claims it, and its content is never
//! readable by another account, not even while it is being written.
//!
//! Everything the adapter keeps beside a token file is named `.ma2a-a2a-…`, a prefix no token
//! file may carry, in any ASCII letter case:
//!
//! - `.ma2a-a2a-locks/NAME` is the lock for the token file `NAME` in that directory. The lock
//!   carries the token file's own name, so the file system decides which spellings name one
//!   file, and every Runtime of this account, whatever its state directory, contends for the
//!   same lock.
//! - `.ma2a-a2a-stage-HEX/` is a fresh private directory the token is written in before it is
//!   renamed into place, so the file is private from the moment it exists.

use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
};

use crate::AppError;

#[cfg(windows)]
#[path = "token_file_windows.rs"]
mod windows;

/// The prefix of every name the adapter keeps beside a token file.
const RESERVED_PREFIX: &str = ".ma2a-a2a-";
/// The private directory holding the locks of the token files beside it.
const LOCK_DIRECTORY: &str = ".ma2a-a2a-locks";
/// How many fresh staging names are tried before giving up.
const STAGING_ATTEMPTS: usize = 8;

#[cfg(unix)]
type ParentPin = ();
#[cfg(windows)]
type ParentPin = std::fs::File;

/// The token file's directory, resolved (and pinned on Windows), and its name.
///
/// The directory is resolved once, so a link on the given path pointed elsewhere afterwards
/// cannot move the lock, the staging, the token, or its removal into another directory.
fn locate(path: &Path) -> Result<(ParentPin, PathBuf, &OsStr), AppError> {
    let name = ma2a_services::client::resume::destination_file_name(path).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidInput {
            AppError::Invalid(error.to_string())
        } else {
            AppError::Io(error)
        }
    })?;
    if is_reserved(name) {
        return Err(AppError::Usage(
            "--token-file cannot start with `.ma2a-a2a-`, which the adapter keeps for itself",
        ));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    #[cfg(unix)]
    let (pin, parent) = ((), std::fs::canonicalize(parent)?);
    #[cfg(windows)]
    let (pin, parent) = ma2a_services::windows_files::pin_directory(parent)?;
    if parent.components().any(
        |component| matches!(component, std::path::Component::Normal(part) if is_reserved(part)),
    ) {
        return Err(AppError::Usage(
            "--token-file cannot be inside a directory the adapter keeps for itself",
        ));
    }
    Ok((pin, parent, name))
}

fn is_reserved(name: &OsStr) -> bool {
    name.as_encoded_bytes()
        .get(..RESERVED_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(RESERVED_PREFIX.as_bytes()))
}

fn store_error(error: ma2a_store::StoreError) -> AppError {
    AppError::Io(io::Error::other(error))
}

/// Claims the token file at `path` for as long as the returned lock file stays open.
///
/// A second adapter naming the same token file, by any spelling or from any state directory,
/// is refused here, before it writes anything, so a running adapter's published token file is
/// never replaced underneath its clients. The lock directory must be private to this account;
/// one that is not is refused and left as it was. The empty lock file stays behind: removing
/// it could let two claims race.
#[cfg(test)]
pub(super) fn claim(path: &Path) -> Result<Claim, AppError> {
    claim_with(path, None, || {})
}

/// Claims the token file at `path` and publishes `token` to it while serializing missing-token
/// initialization across callers in the same directory.
pub(super) fn claim_published(path: &Path, token: &str) -> Result<Claim, AppError> {
    claim_with(path, Some(token), || {})
}

#[cfg(all(test, windows))]
pub(super) fn claim_published_with_hook(
    path: &Path,
    token: &str,
    before_publish: impl FnOnce(),
) -> Result<Claim, AppError> {
    claim_with(path, Some(token), before_publish)
}

fn claim_with(
    path: &Path,
    token: Option<&str>,
    before_publish: impl FnOnce(),
) -> Result<Claim, AppError> {
    let (parent_pin, parent, name) = locate(path)?;
    let locks = parent.join(LOCK_DIRECTORY);
    ma2a_store::ensure_private_directory(&locks, "A2A lock directory").map_err(store_error)?;
    #[cfg(windows)]
    let locks_pin = ma2a_services::windows_files::pin_private_directory(&locks)?;
    #[cfg(windows)]
    let _init_lock = windows::acquire_init_lock(&locks)?;
    #[cfg(windows)]
    let lease_name = windows::lease_name(&parent, name)?;
    #[cfg(not(windows))]
    let lease_name = name.to_os_string();
    if is_reserved(&lease_name) {
        return Err(AppError::Usage(
            "--token-file cannot start with `.ma2a-a2a-`, which the adapter keeps for itself",
        ));
    }
    let path = parent.join(&lease_name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let lock = options.open(locks.join(&lease_name))?;
    match lock.try_lock() {
        Ok(()) => {
            before_publish();
            if let Some(token) = token {
                #[cfg(windows)]
                windows::write_staged(
                    (parent_pin.try_clone()?, &parent),
                    (&lease_name, token),
                    std::iter::repeat_with(random_name),
                )?;
                #[cfg(not(windows))]
                write_private(&path, token)?;
            }
            Ok(Claim {
                _lock: lock,
                #[cfg(windows)]
                _locks_pin: locks_pin,
                _parent_pin: parent_pin,
                path,
            })
        }
        Err(std::fs::TryLockError::WouldBlock) => Err(AppError::Usage(
            "another adapter is serving with this token file; give this one its own --token-file",
        )),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

/// A claimed token file, in its resolved directory.
#[derive(Debug)]
pub(super) struct Claim {
    _lock: std::fs::File,
    #[cfg(windows)]
    _locks_pin: std::fs::File,
    _parent_pin: ParentPin,
    path: PathBuf,
}

impl Claim {
    /// The token file's path below its resolved directory, which every later step uses.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

/// A published token file, removed when dropped while it still holds this token, so an
/// adapter that fails after publishing, even before it reports ready, leaves none behind.
pub(super) struct Published<'a> {
    pub(super) path: &'a Path,
    pub(super) token: &'a str,
}

impl Drop for Published<'_> {
    fn drop(&mut self) {
        remove_if_ours(self.path, self.token);
    }
}

/// Writes `token` to `path`, readable only by this user, replacing any earlier file.
#[cfg(any(unix, test))]
pub(super) fn write_private(path: &Path, token: &str) -> Result<(), AppError> {
    write_staged(path, token, std::iter::repeat_with(random_name))
}

fn random_name() -> String {
    let mut bytes = [0_u8; 32];
    // A failed random source yields a fixed name, which `create_new` refuses when taken.
    let _filled = getrandom::fill(&mut bytes);
    let hex = blake3::Hash::from_bytes(bytes).to_hex();
    format!(
        "{RESERVED_PREFIX}stage-{}",
        hex.get(..32).unwrap_or_default()
    )
}

/// Writes `token` in a fresh private directory named by the first free name in `names`, then
/// renames it into place.
///
/// The directory is created owner-only (on Windows, with a protected ACL its children
/// inherit), so the token file inherits nothing from a shared parent directory, and no handle
/// to it can be opened by another account before it is protected. A name already taken, by
/// anything, is left alone and the next one tried. Only what this call created is removed.
#[cfg(any(unix, test))]
fn write_staged(
    path: &Path,
    token: &str,
    names: impl IntoIterator<Item = String>,
) -> Result<(), AppError> {
    let (parent_pin, parent, name) = locate(path)?;
    #[cfg(windows)]
    {
        let lease_name = windows::lease_name(&parent, name)?;
        if is_reserved(&lease_name) {
            return Err(AppError::Usage(
                "--token-file cannot start with `.ma2a-a2a-`, which the adapter keeps for itself",
            ));
        }
        windows::write_staged((parent_pin, &parent), (&lease_name, token), names)
    }
    #[cfg(unix)]
    {
        let () = parent_pin;
        let mut staging = None;
        for candidate in names.into_iter().take(STAGING_ATTEMPTS) {
            let directory = parent.join(candidate);
            match ma2a_store::create_private_directory(&directory) {
                Ok(()) => {
                    staging = Some(directory);
                    break;
                }
                Err(ma2a_store::StoreError::Io(error))
                    if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(store_error(error)),
            }
        }
        let staging = staging.ok_or_else(|| io::Error::other("no free staging name"))?;
        let staged = staging.join("token");
        let written = publish(&staged, &parent.join(name), token);
        if written.is_err() {
            let _removed = std::fs::remove_file(&staged);
        }
        let _removed = std::fs::remove_dir(&staging);
        written
    }
}

#[cfg(unix)]
fn publish(staged: &Path, destination: &Path, token: &str) -> Result<(), AppError> {
    use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut file = options.open(staged)?;
    ma2a_store::protect_private_file(staged, "A2A token").map_err(store_error)?;
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    drop(file);
    Ok(std::fs::rename(staged, destination)?)
}

/// Removes `path` only while it still holds `token`: another adapter that wrote its own token
/// there since keeps it when this one stops.
pub(super) fn remove_if_ours(path: &Path, token: &str) {
    if holds(path, token).unwrap_or(false) {
        let _removed = std::fs::remove_file(path);
    }
}

/// Whether `path` is a regular file, not a link, holding exactly `token`. Nothing past one byte
/// more than the token is read, and a FIFO put there cannot block the stop.
fn holds(path: &Path, token: &str) -> std::io::Result<bool> {
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Ok(false);
    }
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags};
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        std::fs::File::from(rustix::fs::open(path, flags, Mode::empty())?)
    };
    // The entry itself is opened, never what a link swapped in after the check points to.
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(false);
        }
        file
    };
    if !file.metadata()?.is_file() {
        return Ok(false);
    }
    let limit = u64::try_from(token.len())
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut held = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(file, limit), &mut held)?;
    Ok(held == token.as_bytes())
}

#[cfg(test)]
#[path = "token_file_tests.rs"]
mod tests;
