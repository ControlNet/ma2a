//! The adapter's token file: one adapter at a time claims it, and its content is never
//! readable by another account, not even while it is being written.

use std::{
    ffi::OsStr,
    fs::{File, OpenOptions, TryLockError},
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use crate::AppError;

/// The token file's resolved parent directory and file name.
fn locate(path: &Path) -> Result<(PathBuf, &OsStr), AppError> {
    let name = ma2a_services::client::resume::destination_file_name(path).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidInput {
            AppError::Invalid(error.to_string())
        } else {
            AppError::Io(error)
        }
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok((std::fs::canonicalize(parent)?, name))
}

fn lock_path(parent: &Path, name: &OsStr) -> PathBuf {
    let mut file_name = name.to_os_string();
    file_name.push(".lock");
    parent.join(file_name)
}

fn temp_path(parent: &Path) -> PathBuf {
    let mut bytes = [0_u8; 32];
    // A failed random source yields a fixed name, which `create_new` refuses when taken.
    let _filled = getrandom::fill(&mut bytes);
    let hex = blake3::Hash::from_bytes(bytes).to_hex();
    parent.join(format!(
        ".ma2a-token-{}.tmp",
        hex.get(..24).unwrap_or_default()
    ))
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
    }
    #[cfg(windows)]
    {
        match ma2a_services::windows_files::create_protected_file(path) {
            Ok(file) => drop(file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        OpenOptions::new().write(true).open(path)
    }
}

fn create_private_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(windows)]
    {
        ma2a_services::windows_files::create_protected_file(path)
    }
}

fn write_in(parent: &Path, name: &OsStr, token: &str) -> Result<(), AppError> {
    let temp = temp_path(parent);
    let mut file = create_private_file(&temp)?;
    let published = (|| -> io::Result<()> {
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, parent.join(name))
    })();
    if let Err(error) = published {
        let _removed = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}

/// Claims the token file at `path` for as long as the returned lock file stays open.
#[cfg(test)]
pub(super) fn claim(path: &Path) -> Result<Claim, AppError> {
    claim_with(path, None)
}

/// Claims the token file at `path` and publishes `token` to it.
pub(super) fn claim_published(path: &Path, token: &str) -> Result<Claim, AppError> {
    claim_with(path, Some(token))
}

fn claim_with(path: &Path, token: Option<&str>) -> Result<Claim, AppError> {
    let (parent, name) = locate(path)?;
    let lock = open_lock_file(&lock_path(&parent, name))?;
    match lock.try_lock() {
        Ok(()) => {
            if let Some(token) = token {
                write_in(&parent, name, token)?;
            }
            Ok(Claim {
                _lock: lock,
                path: parent.join(name),
            })
        }
        Err(TryLockError::WouldBlock) => Err(AppError::Usage(
            "another adapter is serving with this token file; give this one its own --token-file",
        )),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// A claimed token file, in its resolved directory.
#[derive(Debug)]
pub(super) struct Claim {
    _lock: File,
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
#[cfg(test)]
pub(super) fn write_private(path: &Path, token: &str) -> Result<(), AppError> {
    let (parent, name) = locate(path)?;
    write_in(&parent, name, token)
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
fn holds(path: &Path, token: &str) -> io::Result<bool> {
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Ok(false);
    }
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags};
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        File::from(rustix::fs::open(path, flags, Mode::empty())?)
    };
    // The entry itself is opened, never what a link swapped in after the check points to.
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        let file = OpenOptions::new()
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
    io::Read::read_to_end(&mut io::Read::take(file, limit), &mut held)?;
    Ok(held == token.as_bytes())
}

#[cfg(test)]
#[path = "token_file_tests.rs"]
mod tests;
