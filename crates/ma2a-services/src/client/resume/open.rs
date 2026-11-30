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
        let destination = destination.to_path_buf();
        let source = source.to_owned();
        tokio::task::spawn_blocking(move || open_blocking(&destination, (source, resume)))
            .await
            .map_err(io::Error::other)?
    }
}

fn open_blocking(destination: &Path, (source, resume): (String, bool)) -> io::Result<Partial> {
    let name = place::file_name(destination)?.to_os_string();
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (helpers, lease) = Helpers::open(parent, &name)?;
    let part = place::partial_name(&name);
    let sidecar = place::suffixed(&part, ".meta");
    let staged = place::suffixed(&sidecar, ".tmp");
    let held = std::sync::Arc::new(std::sync::Mutex::new(Some(super::Held { helpers, lease })));
    let opened = open_checked_partial(
        (&held, &name, (&part, &sidecar, &staged)),
        (&source, resume),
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
    Ok(Partial {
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

fn open_checked_partial(
    (held, name, (part, sidecar, staged)): (
        &std::sync::Mutex<Option<super::Held>>,
        &std::ffi::OsStr,
        (&std::ffi::OsStr, &std::ffi::OsStr, &std::ffi::OsStr),
    ),
    (source, resume): (&str, bool),
) -> io::Result<sidecar::Continued> {
    super::with_held(held, |held| {
        let helpers = &held.helpers;
        claim::ensure_ours(&helpers.directory, (part, sidecar, staged))?;
        if helpers
            .directory
            .is_linked(part, (&helpers.parent.0, name))?
        {
            // Break any surviving hard link to the destination or another alias rather than
            // truncating or writing through it.
            remove_if_present(&helpers.directory, part)?;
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
        let file = helpers.directory.open_file(part, Open::Truncate)?;
        remove_if_present(&helpers.directory, sidecar)?;
        Ok((file, 0, None, blake3::Hasher::new()))
    })
}
