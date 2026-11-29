use std::{
    ffi::OsStr,
    io::{self, Read as _, Write as _},
};

use super::{
    Anchor, CREATED, CREATED_CONTENT, LOCKS, Open, PRIVATE_DIRECTORY, is_retryable_tidy_conflict,
    tidy_backoff,
};

/// Removes `locks` once empty and `directory` once empty and still ours.
pub(super) fn directory(
    (parent, directory, made_locks): (&Anchor, Anchor, bool),
    (before_remove_dir, after_verify): (impl FnOnce(), impl FnOnce()),
) {
    let ours = is_marked(&directory);
    let locks_left = (ours || made_locks) && remove_locks_dir(&directory);
    // Another download still holds a lease: the marker stays for its end to tidy, since
    // taking it away even for a moment can make that end leave everything behind.
    if !ours || locks_left {
        return;
    }
    let created = OsStr::new(CREATED);
    if !parent
        .names_directory(OsStr::new(PRIVATE_DIRECTORY), &directory)
        .unwrap_or(false)
    {
        return;
    }
    let expected_id = directory.id().ok();
    #[cfg(unix)]
    {
        let _ = &after_verify;
        if directory.remove_file(created).is_err() {
            return;
        }
        before_remove_dir();
        // POSIX has no handle-based or identity-conditional rmdir/unlinkat(AT_REMOVEDIR).
        // Keeping `directory` open prevents inode reuse, so re-checking identity right
        // before `remove_dir` narrows the race to the irreducible statat -> unlinkat
        // boundary (where any actor able to replace `.ma2a-downloads` already holds write
        // permission on `parent`, `AT_REMOVEDIR` only removes empty directories, and the
        // failure branch re-verifies identity and privacy on the held handle before marking).
        let still_ours = expected_id.is_some_and(|id| {
            parent
                .names(OsStr::new(PRIVATE_DIRECTORY), id)
                .unwrap_or(false)
        });
        if !still_ours {
            return;
        }
        if parent.remove_dir(OsStr::new(PRIVATE_DIRECTORY)).is_err()
            && parent
                .names_directory(OsStr::new(PRIVATE_DIRECTORY), &directory)
                .unwrap_or(false)
            && directory.is_private().unwrap_or(false)
        {
            let _marked = mark(&directory);
        }
    }
    #[cfg(not(unix))]
    {
        // The held directory cannot be removed on Windows while it is pinned; `created` is
        // removed only after `remove_verified_dir_with` holds the DELETE handle so a
        // concurrent download never observes a marked directory without its marker.
        drop(directory);
        before_remove_dir();
        if let Some(expected_id) = expected_id {
            let _removed = parent.remove_verified_dir_with(
                (OsStr::new(PRIVATE_DIRECTORY), expected_id),
                (
                    |path| {
                        after_verify();
                        std::fs::remove_file(path.join(created))
                    },
                    |path, handle| {
                        if Anchor::handle_is_private(handle).unwrap_or(false) {
                            let _marked = mark_path(path);
                        }
                    },
                ),
            );
        }
    }
}

/// Marks `directory` as made by a download; an existing file of that name is left alone.
pub(super) fn mark(directory: &Anchor) -> io::Result<()> {
    write_marker(directory.open_file(OsStr::new(CREATED), Open::New))
}

#[cfg(not(unix))]
fn mark_path(directory: &std::path::Path) -> io::Result<()> {
    write_marker(
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join(CREATED)),
    )
}

fn write_marker(opened: io::Result<std::fs::File>) -> io::Result<()> {
    let mut file = match opened {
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

fn remove_locks_dir(directory: &Anchor) -> bool {
    for attempt in 0..4 {
        match directory.remove_dir(OsStr::new(LOCKS)) {
            Ok(()) => return false,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
            Err(error) if attempt < 3 && is_retryable_tidy_conflict(&error) => {
                tidy_backoff(attempt);
            }
            Err(_) => return true,
        }
    }
    true
}
