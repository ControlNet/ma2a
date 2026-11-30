use std::{
    ffi::OsStr,
    io::{self, Read as _, Write as _},
};

use super::{Anchor, CREATED, CREATED_CONTENT, LOCKS, Open, PRIVATE_DIRECTORY};

/// Removes `locks` once empty and `directory` once empty and marked as ours.
pub(super) fn directory((parent, directory, made_locks): (&Anchor, Anchor, bool)) {
    let ours = is_marked(&directory);
    if ours || made_locks {
        match directory.remove_dir(OsStr::new(LOCKS)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return,
        }
    }
    if !ours {
        return;
    }
    let _removed = directory.remove_file(OsStr::new(CREATED));
    drop(directory);
    let _removed = parent.remove_dir(OsStr::new(PRIVATE_DIRECTORY));
}

/// Marks `directory` as made by a download; an existing file of that name is left alone.
pub(super) fn mark(directory: &Anchor) -> io::Result<()> {
    let mut file = match directory.open_file(OsStr::new(CREATED), Open::New) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        file => file?,
    };
    file.write_all(CREATED_CONTENT)?;
    file.sync_all()
}

/// Whether `directory` carries a download's marker, with exactly its content.
fn is_marked(directory: &Anchor) -> bool {
    let mut content = Vec::new();
    directory
        .open_file(OsStr::new(CREATED), Open::Read)
        .and_then(|file| {
            let limit = u64::try_from(CREATED_CONTENT.len()).unwrap_or(u64::MAX) + 1;
            file.take(limit).read_to_end(&mut content)
        })
        .is_ok_and(|_| content == CREATED_CONTENT)
}
