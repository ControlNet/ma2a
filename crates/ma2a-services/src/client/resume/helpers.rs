//! The directories one download works in, opened once when it starts.
//!
//! The destination's directory, the private directory beside it, and its lock directory are
//! held for the whole download, and every helper file is reached through them. A rename of the
//! destination's directory afterwards therefore never redirects the download into another
//! directory that carries the same names: publishing then refuses, keeping the progress.

use std::{
    ffi::OsStr,
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
};

use super::{
    anchor::{Anchor, Open},
    lease::{Lease, in_progress},
    place::{
        CREATED, CREATED_CONTENT, LOCKS, PRIVATE_DIRECTORY, foreign_directory,
        is_foreign_directory_error, is_retryable_tidy_conflict, tidy_backoff,
    },
};

/// How often a private directory another download removed or is removing meanwhile is retried.
const ATTEMPTS: usize = 12;

/// Result of attempting to finish opening inside `.ma2a-downloads`.
enum Inside {
    Opened(Helpers, Lease),
    Gone,
    Conflict,
}

/// The held directories of one download.
#[derive(Debug)]
pub(super) struct Helpers {
    /// The destination's directory, and the path it was opened by.
    pub(super) parent: (Anchor, PathBuf),
    /// The private directory beside the destination.
    pub(super) directory: Anchor,
    /// The lock directory inside it.
    pub(super) locks: Anchor,
    /// Whether this download made the lock directory.
    made_locks: bool,
}

impl Helpers {
    /// Opens the directories of a download to `name` in `parent`, making the private
    /// directory when missing, and takes the destination's lease.
    ///
    /// An existing private directory is used only when this account owns it and no other
    /// account may enter it; anything else carrying its name is refused and kept.
    ///
    /// `check` runs once `parent` is held and before anything is made in it; the held directory
    /// must then still be the one `parent` names.
    pub(super) fn open(
        parent: &Path,
        name: &OsStr,
        check: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<(Self, Lease)> {
        let private = OsStr::new(PRIVATE_DIRECTORY);
        for attempt in 0..ATTEMPTS {
            let can_retry = attempt + 1 < ATTEMPTS;
            let anchor = Anchor::open(parent)?;
            check()?;
            if !anchor.is_at(parent)? {
                return Err(io::Error::other(
                    "the destination's directory was moved or replaced while it was opened",
                ));
            }
            let created = match anchor.mkdir_private(private) {
                Ok(()) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(error) if can_retry && is_retryable_tidy_conflict(&error) => {
                    tidy_backoff(attempt);
                    continue;
                }
                Err(error) => return Err(error),
            };
            let directory = match anchor.child(private) {
                Ok(directory) => directory,
                // Removed by a download that ended meanwhile; make it again.
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) if can_retry && is_retryable_tidy_conflict(&error) => {
                    tidy_backoff(attempt);
                    continue;
                }
                Err(error) if is_foreign_directory_error(&error) => {
                    return Err(foreign_directory());
                }
                Err(error) => return Err(error),
            };
            if !directory.is_private()? {
                return Err(foreign_directory());
            }
            match Self::inside((anchor, parent), directory, (created, name, can_retry))? {
                Inside::Opened(helpers, lease) => return Ok((helpers, lease)),
                Inside::Gone => {}
                Inside::Conflict => tidy_backoff(attempt),
            }
        }
        Err(in_progress())
    }

    /// Finishes opening inside the private `directory`; `Gone` or `Conflict` when another
    /// download removed or is removing it meanwhile.
    fn inside(
        (parent, path): (Anchor, &Path),
        directory: Anchor,
        (created, name, can_retry): (bool, &OsStr, bool),
    ) -> io::Result<Inside> {
        if created && let Err(error) = mark(&directory) {
            return retry_inside(error, can_retry);
        }
        let made_locks = match directory.mkdir_private(OsStr::new(LOCKS)) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(error) => return retry_inside(error, can_retry),
        };
        let locks = match directory.child(OsStr::new(LOCKS)) {
            Ok(locks) => locks,
            Err(error) => return retry_inside(error, can_retry),
        };
        let lease = match Lease::acquire(&locks, name) {
            Ok(lease) => lease,
            Err(error) => return retry_inside(error, can_retry),
        };
        let helpers = Self {
            parent: (parent, path.to_path_buf()),
            directory,
            locks,
            made_locks,
        };
        // The private directory, or its lock directory, may have been removed and made again
        // by other downloads between opening and locking; then this lease guards nothing.
        if !helpers.still_named()? {
            lease.release(&helpers.locks);
            return Ok(Inside::Gone);
        }
        Ok(Inside::Opened(helpers, lease))
    }

    fn still_named(&self) -> io::Result<bool> {
        Ok(self
            .parent
            .0
            .names_directory(OsStr::new(PRIVATE_DIRECTORY), &self.directory)?
            && self
                .directory
                .names_directory(OsStr::new(LOCKS), &self.locks)?)
    }

    /// Removes the lock directory once no lease is left in it, and the private directory once
    /// it is empty, but only what a download made: an operator's own directory, its own lock
    /// directory, and its own file named like the marker are kept as they are.
    pub(super) fn tidy(self) {
        self.tidy_with(|| {});
    }

    fn tidy_with(self, before_remove_dir: impl FnOnce()) {
        self.tidy_hooks(before_remove_dir, || {});
    }

    #[cfg(all(test, windows))]
    fn tidy_after_verify(self, after_verify: impl FnOnce()) {
        self.tidy_hooks(|| {}, after_verify);
    }

    fn tidy_hooks(self, before_remove_dir: impl FnOnce(), after_verify: impl FnOnce()) {
        let Self {
            parent: (parent, _),
            directory,
            locks,
            made_locks,
        } = self;
        drop(locks);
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
                        |path| {
                            let _marked = mark_path(path);
                        },
                    ),
                );
            }
        }
    }
}

/// Marks `directory` as made by a download; an existing file of that name is left alone.
fn mark(directory: &Anchor) -> io::Result<()> {
    write_marker(directory.open_file(OsStr::new(CREATED), Open::New))
}

#[cfg(not(unix))]
fn mark_path(directory: &Path) -> io::Result<()> {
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

fn retry_inside(error: io::Error, can_retry: bool) -> io::Result<Inside> {
    if error.kind() == io::ErrorKind::NotFound {
        Ok(Inside::Gone)
    } else if can_retry && is_retryable_tidy_conflict(&error) {
        Ok(Inside::Conflict)
    } else {
        Err(error)
    }
}

#[cfg(all(test, unix))]
#[path = "helpers_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "helpers_windows_tests.rs"]
mod windows_tests;
