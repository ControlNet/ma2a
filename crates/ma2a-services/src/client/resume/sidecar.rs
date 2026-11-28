//! Sidecar metadata persistence and resumption prefix hashing.

use std::{
    ffi::OsStr,
    io::{self, Read as _, Write as _},
    sync::Mutex,
};

use ma2a_core::service::{ContentIdentity, MAX_DATA_CHUNK_LEN};

use super::{
    Held,
    anchor::{Anchor, Open},
    with_held,
};

pub(super) const SIDECAR_MAGIC: &str = "ma2a-download v1";

pub(super) type Continued = (std::fs::File, u64, Option<ContentIdentity>, blake3::Hasher);

/// Writes and syncs the staged sidecar, renames it into place, and syncs the helper and parent
/// directories on Unix while keeping the destination lease and anchors held.
pub(super) fn publish(
    held: &Mutex<Option<Held>>,
    (staged, sidecar): (&OsStr, &OsStr),
    text: &str,
) -> io::Result<()> {
    with_held(held, |held| {
        let directory = &held.helpers.directory;
        let mut file = directory.open_file(staged, Open::Truncate)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        directory.rename(staged, (directory, sidecar))?;
        #[cfg(unix)]
        {
            directory.sync()?;
            held.helpers.parent.0.sync()?;
        }
        Ok(())
    })
}

/// Reopens a partial file whose sidecar names `source`, hashing the prefix it already holds.
pub(super) fn continued(
    directory: &Anchor,
    (part, sidecar): (&OsStr, &OsStr),
    source: &str,
) -> io::Result<Option<Continued>> {
    let mut text = String::new();
    match directory.open_file(sidecar, Open::Read) {
        Ok(mut file) => drop(file.read_to_string(&mut text)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut lines = text.lines();
    let (Some(SIDECAR_MAGIC), Some(named), Some(size), Some(modified), None) = (
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next(),
    ) else {
        return Ok(None);
    };
    let (Ok(size), Ok(modified)) = (size.parse::<u64>(), modified.parse::<u64>()) else {
        return Ok(None);
    };
    let mut file = match directory.open_file(part, Open::Existing) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // Reading to the end leaves the file positioned there, where the content continues.
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0_u8; MAX_DATA_CHUNK_LEN];
    let mut offset = 0_u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(buffer.get(..read).unwrap_or_default());
        offset = offset.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
    }
    if named != source || offset > size {
        return Ok(None);
    }
    let identity = ContentIdentity::new(size, modified);
    Ok(Some((file, offset, Some(identity), hasher)))
}
