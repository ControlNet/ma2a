//! Opening or resuming a partial download and breaking stale hard-link aliases.

use std::{io, path::Path};

use super::{Helpers, Partial, anchor::Open, claim, place, remove_if_present, sidecar, take_held};

impl Partial {
    /// Opens the partial download of `source` into `destination`.
    ///
    /// With `resume`, a partial file whose sidecar names the same source continues from its
    /// length; anything else starts over from an empty partial file.
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::WouldBlock`] while another download holds `destination`, or
    /// another local file error.
    pub async fn open(destination: &Path, source: &str, resume: bool) -> io::Result<Self> {
        Self::open_checked(destination, (source, resume), || Ok(None)).await
    }

    /// Opens like [`Partial::open`], running `check` once the destination's directory is held
    /// and before any helper file is made, changed, or removed; an error from `check`, or a
    /// returned directory handle whose identity differs from the held destination directory, ends
    /// the open with nothing touched.
    ///
    /// # Errors
    /// Returns the error from `check`, or one [`Partial::open`] returns.
    pub async fn open_checked(
        destination: &Path,
        (source, resume): (&str, bool),
        check: impl Fn() -> io::Result<Option<std::fs::File>> + Send + 'static,
    ) -> io::Result<Self> {
        let destination = destination.to_path_buf();
        let source = source.to_owned();
        tokio::task::spawn_blocking(move || {
            Self::open_blocking(&destination, (source, resume), &check)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) fn open_blocking(
        destination: &Path,
        (source, resume): (String, bool),
        check: &dyn Fn() -> io::Result<Option<std::fs::File>>,
    ) -> io::Result<Self> {
        Self::open_blocking_with(
            destination,
            (source, resume),
            (check, std::fs::File::sync_all),
        )
    }

    pub(super) fn open_blocking_with(
        destination: &Path,
        (source, resume): (String, bool),
        (check, sync_part): (
            &dyn Fn() -> io::Result<Option<std::fs::File>>,
            impl FnOnce(&std::fs::File) -> io::Result<()>,
        ),
    ) -> io::Result<Self> {
        let name = place::file_name(destination)?.to_os_string();
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let (helpers, lease) = Helpers::open(parent, &name, check)?;
        // When an 8.3 alias resolved to a differently named existing entry, bind the helper
        // files and final publication to that actual entry name while preserving case variants.
        let name = if lease
            .key()
            .as_encoded_bytes()
            .eq_ignore_ascii_case(name.as_encoded_bytes())
        {
            name
        } else {
            lease.key().to_os_string()
        };
        if place::is_private_directory(&name)
            || (cfg!(windows) && crate::files::is_windows_reserved(&name.to_string_lossy()))
        {
            lease.release(&helpers.locks);
            helpers.tidy();
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "`{}` is reserved for MA2A downloads; choose another name",
                    place::PRIVATE_DIRECTORY
                ),
            ));
        }
        let part = place::partial_name(&name);
        let sidecar = place::suffixed(&part, ".meta");
        let staged = place::suffixed(&sidecar, ".tmp");
        let held = std::sync::Arc::new(std::sync::Mutex::new(Some(super::Held { helpers, lease })));
        let opened = open_checked_partial(
            (&held, &name, (&part, &sidecar, &staged)),
            ((&source, resume), sync_part),
        );
        let (file, offset, identity, hasher) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                if let Ok((helpers, lease)) = take_held(&held) {
                    lease.release(&helpers.locks);
                    helpers.tidy();
                }
                return Err(error);
            }
        };
        Ok(Self {
            name,
            held,
            part,
            sidecar,
            staged,
            source,
            file: tokio::fs::File::from_std(file),
            offset,
            identity,
            hasher,
        })
    }
}

fn open_checked_partial(
    (held, name, (part, sidecar, staged)): (
        &std::sync::Mutex<Option<super::Held>>,
        &std::ffi::OsStr,
        (&std::ffi::OsStr, &std::ffi::OsStr, &std::ffi::OsStr),
    ),
    ((source, resume), sync_part): ((&str, bool), impl FnOnce(&std::fs::File) -> io::Result<()>),
) -> io::Result<sidecar::Continued> {
    super::with_held(held, |held| {
        let helpers = &held.helpers;
        claim::ensure_ours(&helpers.directory, (part, sidecar, staged))?;
        if helpers
            .directory
            .is_linked(part, (&helpers.parent.0, name))?
        {
            // Break any surviving hard link to the destination or another alias rather than
            // truncating or writing through it; sync the helper directory before forgetting the
            // sidecar.
            remove_if_present(&helpers.directory, part)?;
            #[cfg(unix)]
            helpers.directory.sync()?;
            remove_if_present(&helpers.directory, sidecar)?;
            let file = helpers.directory.open_file(part, Open::New)?;
            return Ok((file, 0, None, blake3::Hasher::new()));
        }
        let continued = if resume {
            sidecar::continued(&helpers.directory, (part, sidecar), source)?
        } else {
            None
        };
        if let Some(continued) = continued {
            return Ok(continued);
        }
        // Empty and sync the partial file before forgetting its sidecar, so a crash
        // cannot persist the sidecar removal while the partial file is still non-empty.
        let file = helpers.directory.open_file(part, Open::Truncate)?;
        sync_part(&file)?;
        remove_if_present(&helpers.directory, sidecar)?;
        Ok((file, 0, None, blake3::Hasher::new()))
    })
}
