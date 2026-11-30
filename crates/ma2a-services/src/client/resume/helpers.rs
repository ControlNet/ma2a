//! The directories one download works in, opened once when it starts.
//!
//! The destination's directory, the private directory beside it, and its lock directory are
//! held for the whole download, and every helper file is reached through them. A rename of the
//! destination's directory afterwards therefore never redirects the download into another
//! directory that carries the same names: publishing then refuses, keeping the progress.

use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
};

#[path = "helpers_tidy.rs"]
mod tidy;

use super::{
    anchor::{Anchor, Open},
    lease::{Lease, in_progress},
    place::{
        CREATED, CREATED_CONTENT, LOCKS, PRIVATE_DIRECTORY, foreign_directory,
        is_foreign_directory_error,
    },
};

/// How often a private directory another download removed meanwhile is retried.
const ATTEMPTS: usize = 12;

/// Result of attempting to finish opening inside `.ma2a-downloads`.
enum Inside {
    Opened(Helpers, Lease),
    Gone,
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
    pub(super) fn open(parent: &Path, name: &OsStr) -> io::Result<(Self, Lease)> {
        let private = OsStr::new(PRIVATE_DIRECTORY);
        let mut created_private = false;
        for _ in 0..ATTEMPTS {
            let anchor = Anchor::open(parent)?;
            let created = match anchor.mkdir_private(private) {
                Ok(()) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(error) => return Err(error),
            };
            created_private |= created;
            let directory = match anchor.child(private) {
                Ok(directory) => directory,
                // Removed by a download that ended meanwhile; make it again.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    created_private = false;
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
            match Self::inside(
                (anchor, parent),
                directory,
                (created, created_private, name),
            )? {
                Inside::Opened(helpers, lease) => return Ok((helpers, lease)),
                Inside::Gone => created_private = false,
            }
        }
        Err(in_progress())
    }

    /// Finishes opening inside the private `directory`; `Gone` when another download removed it
    /// meanwhile.
    fn inside(
        (parent, path): (Anchor, &Path),
        directory: Anchor,
        (created, owned, name): (bool, bool, &OsStr),
    ) -> io::Result<Inside> {
        if created && let Err(error) = tidy::mark(&directory) {
            return finish_inside(error, None);
        }
        let made_locks = match directory.mkdir_private(OsStr::new(LOCKS)) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(error) => {
                return finish_inside(error, owned.then_some((parent, directory, None, false)));
            }
        };
        let locks = match directory.child(OsStr::new(LOCKS)) {
            Ok(locks) => locks,
            Err(error) => {
                return finish_inside(
                    error,
                    (owned || made_locks).then_some((parent, directory, None, made_locks)),
                );
            }
        };
        let lease = match Lease::acquire(&locks, name) {
            Ok(lease) => lease,
            Err(error) => {
                return finish_inside(
                    error,
                    (owned || made_locks).then_some((parent, directory, Some(locks), made_locks)),
                );
            }
        };
        Ok(Inside::Opened(
            Self {
                parent: (parent, path.to_path_buf()),
                directory,
                locks,
                made_locks,
            },
            lease,
        ))
    }

    /// Removes the lock directory once no lease is left in it, and the private directory once
    /// it is empty, but only what a download made: an operator's own directory, its own lock
    /// directory, and its own file named like the marker are kept as they are.
    pub(super) fn tidy(self) {
        let Self {
            parent: (parent, _),
            directory,
            locks,
            made_locks,
        } = self;
        drop(locks);
        tidy::directory((&parent, directory, made_locks));
    }
}

fn finish_inside(
    error: io::Error,
    cleanup: Option<(Anchor, Anchor, Option<Anchor>, bool)>,
) -> io::Result<Inside> {
    if error.kind() == io::ErrorKind::NotFound {
        return Ok(Inside::Gone);
    }
    if let Some((parent, directory, locks, made_locks)) = cleanup {
        drop(locks);
        tidy::directory((&parent, directory, made_locks));
    }
    Err(error)
}

#[cfg(all(test, unix))]
#[path = "helpers_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "helpers_windows_tests.rs"]
mod windows_tests;
