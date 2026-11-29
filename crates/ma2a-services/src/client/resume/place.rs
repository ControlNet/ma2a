//! What a download's helper files are called, inside the private directory beside the
//! destination.
//!
//! - `HASH.ma2a-part`, with `.meta` and `.meta.tmp`: the partial file, its sidecar, and the
//!   sidecar's staging file. `HASH` follows the destination's exact name, so no helper file
//!   shares a name with another download's, and two destinations a case-sensitive file system
//!   keeps apart keep their own progress.
//! - `locks/NAME`: the lock file of the destination `NAME`. It carries the destination's own
//!   name, so the file system decides which spellings name one destination, and each has a
//!   single writer whatever the volume's name rules.
//! - `created`: present, holding exactly [`CREATED_CONTENT`], only in a private directory a
//!   download made, which a download may therefore remove once nothing else is left in it.

use std::{
    ffi::{OsStr, OsString},
    fmt::Write as _,
    io,
    path::{Path, PathBuf},
};

/// The private directory, beside each destination, that holds its download's helper files.
pub const PRIVATE_DIRECTORY: &str = ".ma2a-downloads";
/// The directory, inside the private one, holding the lock files.
pub(super) const LOCKS: &str = "locks";
/// The marker of a private directory a download created.
pub(super) const CREATED: &str = "created";
/// The marker's exact content; a file named like it with anything else is not a download's.
pub(super) const CREATED_CONTENT: &[u8] = b"ma2a-download-directory v1\n";

/// Returns where the partial file of a download to `destination` lives.
///
/// # Errors
/// Returns [`io::ErrorKind::InvalidInput`] when `destination` has no file name, is named
/// like the private directory itself, or on Windows contains a reserved, colon-containing, or
/// trailing-dot/space component.
pub fn partial_path(destination: &Path) -> io::Result<PathBuf> {
    let name = file_name(destination)?;
    Ok(destination
        .with_file_name(PRIVATE_DIRECTORY)
        .join(partial_name(name)))
}

/// The partial file's name for the destination `name`: 128 bits of BLAKE3 of its exact bytes.
pub(super) fn partial_name(name: &OsStr) -> OsString {
    let digest = blake3::hash(name.as_encoded_bytes());
    let mut stem = String::with_capacity(48);
    for byte in digest.as_bytes().iter().take(16) {
        let _written = write!(stem, "{byte:02x}");
    }
    stem.push_str(".ma2a-part");
    stem.into()
}

/// Whether `name` is the private directory's, in any ASCII case.
pub fn is_private_directory(name: &OsStr) -> bool {
    name.as_encoded_bytes()
        .eq_ignore_ascii_case(PRIVATE_DIRECTORY.as_bytes())
}

/// Returns `destination`'s file name after validating its path components.
///
/// Refuses paths without a terminal file name (including raw trailing separators and terminal
/// dot components) or, on Windows, any component with `<`, `>`, `:`, `"`, `/`, `\`, `|`, `?`,
/// `*`, ASCII control bytes, trailing dots/spaces, or a reserved device name.
///
/// # Errors
/// Returns [`io::ErrorKind::InvalidInput`] when `destination` fails validation.
pub fn destination_file_name(destination: &Path) -> io::Result<&OsStr> {
    let name = destination
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    // `Path::file_name` strips trailing separators and terminal `.` components, so require the
    // raw path bytes to end with the resolved file name itself.
    if !destination
        .as_os_str()
        .as_encoded_bytes()
        .ends_with(name.as_encoded_bytes())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path has no file name",
        ));
    }
    #[cfg(windows)]
    check_windows_components(destination)?;
    Ok(name)
}

/// Returns the destination's file name, refusing one named like the private directory or
/// anything [`destination_file_name`] refuses.
pub(super) fn file_name(destination: &Path) -> io::Result<&OsStr> {
    let name = destination_file_name(destination)?;
    if is_private_directory(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{PRIVATE_DIRECTORY}` is reserved for MA2A downloads; choose another name"),
        ));
    }
    Ok(name)
}

/// Returns whether `part` is forbidden as a Windows file-name component.
///
/// Rejects `<`, `>`, `:`, `"`, `/`, `\`, `|`, `?`, `*`, ASCII control bytes, trailing dots or
/// spaces, and Windows reserved device names.
pub fn is_invalid_windows_component(part: &OsStr) -> bool {
    let bytes = part.as_encoded_bytes();
    bytes.iter().any(|&b| {
        b < 0x20
            || matches!(
                b,
                b'<' | b'>' | b':' | b'"' | b'/' | b'\\' | b'|' | b'?' | b'*'
            )
    }) || bytes.ends_with(b".")
        || bytes.ends_with(b" ")
        || crate::files::is_windows_reserved(&part.to_string_lossy())
}

#[cfg(windows)]
fn check_windows_components(destination: &Path) -> io::Result<()> {
    for component in destination.components() {
        let std::path::Component::Normal(part) = component else {
            continue;
        };
        if is_invalid_windows_component(part) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "`{}` is not a valid Windows file name",
                    part.to_string_lossy()
                ),
            ));
        }
    }
    Ok(())
}

/// Returns `name` with `suffix` appended.
pub(super) fn suffixed(name: &OsStr, suffix: &str) -> OsString {
    let mut name = name.to_os_string();
    name.push(suffix);
    name
}

/// On Windows, a concurrent `tidy` holds `DELETE` access without `FILE_SHARE_DELETE` (causing
/// `ERROR_SHARING_VIOLATION`) and sets delete-pending (`ERROR_ACCESS_DENIED`).
pub(super) fn is_retryable_tidy_conflict(error: &io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    cfg!(windows)
        && (error.kind() == io::ErrorKind::PermissionDenied
            || error.raw_os_error() == Some(ERROR_SHARING_VIOLATION))
}

pub(super) fn tidy_backoff(attempt: usize) {
    if cfg!(windows) {
        std::thread::sleep(std::time::Duration::from_millis(2_u64 << attempt.min(3)));
    }
}

pub(super) fn is_foreign_directory_error(error: &io::Error) -> bool {
    #[cfg(unix)]
    if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
        return true;
    }
    matches!(
        error.kind(),
        io::ErrorKind::NotADirectory | io::ErrorKind::InvalidInput
    )
}

pub(super) fn foreign_directory() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "`{PRIVATE_DIRECTORY}` is not a private directory this account owns, so MA2A downloads cannot use it; move it away and retry"
        ),
    )
}

#[cfg(all(test, windows))]
#[path = "place_windows_tests.rs"]
mod windows_tests;
