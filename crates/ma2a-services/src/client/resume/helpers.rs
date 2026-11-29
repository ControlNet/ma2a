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
        check: &dyn Fn() -> io::Result<Option<std::fs::File>>,
    ) -> io::Result<(Self, Lease)> {
        let private = OsStr::new(PRIVATE_DIRECTORY);
        let mut created_private = false;
        for attempt in 0..ATTEMPTS {
            let can_retry = attempt + 1 < ATTEMPTS;
            let anchor = Anchor::open(parent)?;
            let verified = check()?;
            if let Some(verified) = &verified
                && anchor.id()? != super::anchor::id_of(verified)?
            {
                return Err(io::Error::other(
                    "the destination's directory does not match the verified directory",
                ));
            }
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
            created_private |= created;
            let directory = match anchor.child(private) {
                Ok(directory) => directory,
                // Removed by a download that ended meanwhile; make it again.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    created_private = false;
                    continue;
                }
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
            match Self::inside(
                (anchor, parent),
                directory,
                (created, created_private, name, can_retry),
            )? {
                Inside::Opened(helpers, lease) => return Ok((helpers, lease)),
                Inside::Gone => created_private = false,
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
        (created, owned, name, can_retry): (bool, bool, &OsStr, bool),
    ) -> io::Result<Inside> {
        if created && let Err(error) = tidy::mark(&directory) {
            return retry_inside(error, can_retry);
        }
        let made_locks = match directory.mkdir_private(OsStr::new(LOCKS)) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(error) => {
                return finish_inside(
                    error,
                    can_retry,
                    owned.then_some((parent, directory, None, false)),
                );
            }
        };
        let locks = match directory.child(OsStr::new(LOCKS)) {
            Ok(locks) => locks,
            Err(error) => {
                return finish_inside(
                    error,
                    can_retry,
                    (owned || made_locks).then_some((parent, directory, None, made_locks)),
                );
            }
        };
        let lease_key = match parent.lease_key(name) {
            Ok(key) => key,
            Err(error) => {
                return finish_inside(
                    error,
                    can_retry,
                    (owned || made_locks).then_some((parent, directory, Some(locks), made_locks)),
                );
            }
        };
        if super::place::is_private_directory(&lease_key)
            || (cfg!(windows) && crate::files::is_windows_reserved(&lease_key.to_string_lossy()))
        {
            return finish_inside(
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "`{PRIVATE_DIRECTORY}` is reserved for MA2A downloads; choose another name"
                    ),
                ),
                false,
                (owned || made_locks).then_some((parent, directory, Some(locks), made_locks)),
            );
        }
        let lease = match Lease::acquire(&locks, &lease_key) {
            Ok(lease) => lease,
            Err(error) => {
                return finish_inside(
                    error,
                    can_retry,
                    (owned || made_locks).then_some((parent, directory, Some(locks), made_locks)),
                );
            }
        };
        let helpers = Self {
            parent: (parent, path.to_path_buf()),
            directory,
            locks,
            made_locks,
        };
        // The private directory, or its lock directory, may have been removed and made again
        // by other downloads between opening and locking; then this lease guards nothing.
        match helpers.still_named() {
            Ok(true) => Ok(Inside::Opened(helpers, lease)),
            Ok(false) => {
                lease.release(&helpers.locks);
                Ok(Inside::Gone)
            }
            Err(error) => {
                lease.release(&helpers.locks);
                if owned || made_locks {
                    helpers.tidy();
                }
                Err(error)
            }
        }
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
        tidy::directory(
            (&parent, directory, made_locks),
            (before_remove_dir, after_verify),
        );
    }
}

fn finish_inside(
    error: io::Error,
    can_retry: bool,
    cleanup: Option<(Anchor, Anchor, Option<Anchor>, bool)>,
) -> io::Result<Inside> {
    match retry_inside(error, can_retry) {
        Ok(inside) => Ok(inside),
        Err(error) => {
            if let Some((parent, directory, locks, made_locks)) = cleanup {
                drop(locks);
                tidy::directory((&parent, directory, made_locks), (|| {}, || {}));
            }
            Err(error)
        }
    }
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
