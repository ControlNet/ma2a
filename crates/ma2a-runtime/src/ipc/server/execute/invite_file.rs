//! Writing an invitation ticket file readable only by the current account.

use std::{
    fs::File,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use ma2a_core::ProtocolError;

/// Checks an invitation output path before creating anything: it must name a file with no NUL
/// byte, end with that file name (a trailing separator or `.` asks for a directory), and on
/// Windows use only valid path components.
fn check_destination(path: &str) -> Result<(), ProtocolError> {
    let destination = Path::new(path);
    let name = destination.file_name().and_then(std::ffi::OsStr::to_str);
    if !name.is_some_and(|name| !path.contains('\0') && path.ends_with(name)) {
        return Err(ProtocolError::INVALID_INPUT);
    }
    if cfg!(windows)
        && destination.components().any(|component| {
            matches!(
                component,
                std::path::Component::Normal(part)
                    if ma2a_services::client::resume::is_invalid_windows_component(part)
            )
        })
    {
        return Err(ProtocolError::INVALID_INPUT);
    }
    Ok(())
}

/// Where one ticket is going to be written, created exclusively before the invitation is
/// committed so an existing file or unwritable directory is refused before anything is spent.
/// A destination dropped unwritten removes the empty file it created.
pub(super) struct Destination {
    path: PathBuf,
    file: Option<File>,
}

impl Destination {
    /// Checks `path` and creates the owner-only destination file exclusively.
    pub(super) fn open(path: &str) -> Result<Self, ProtocolError> {
        check_destination(path)?;
        let destination = PathBuf::from(path);
        let file = create_private_file(&destination).map_err(|_| ProtocolError::INVALID_INPUT)?;
        Ok(Self {
            path: destination,
            file: Some(file),
        })
    }

    /// Writes the ticket, flushes it to disk, and removes the file on failure.
    pub(super) fn write(mut self, contents: &[u8]) -> Result<(), ProtocolError> {
        let mut file = self.file.take().ok_or(ProtocolError::INTERNAL)?;
        let written = file
            .write_all(contents)
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_all());
        drop(file);
        if written.is_err() {
            let _removed = std::fs::remove_file(&self.path);
            return Err(ProtocolError::INTERNAL);
        }
        Ok(())
    }
}

impl Drop for Destination {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            drop(file);
            let _removed = std::fs::remove_file(&self.path);
        }
    }
}

fn create_private_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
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

#[cfg(test)]
#[path = "invite_file_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "invite_file_windows_tests.rs"]
mod windows_tests;
