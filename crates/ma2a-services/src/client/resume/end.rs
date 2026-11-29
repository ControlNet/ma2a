//! How a download ends: its verified partial file is published, or everything is discarded.

use std::io;

use tokio::io::AsyncWriteExt as _;

use super::{
    NoClobber, Partial,
    cleanup::{PartCleanup, cleanup_after_publish, discard_helper_files},
    remove_if_present, take_held,
};

#[cfg(windows)]
#[path = "end_windows.rs"]
mod windows;

#[cfg(all(test, windows))]
pub(in crate::client::resume) use windows::publish as windows_publish_for_test;
#[cfg(all(test, windows))]
pub(in crate::client::resume) use windows::test_hooks as windows_test_hooks;

impl Partial {
    /// Publishes the verified partial file as the destination and forgets the sidecar.
    ///
    /// The partial file is renamed from the private directory held since the download began
    /// into the destination's directory held since then too, so it is the very file whose
    /// content was hashed that is published, next to nothing but the destination's own name.
    /// Without `replace` the rename never replaces an existing file. Publishing first
    /// checks that the destination's path still names the held directory and that the partial
    /// file's name still refers to the hashed file; a mismatch fails the download and keeps its
    /// progress for a later resume.
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::AlreadyExists`] when the destination exists and `replace` is
    /// false (the partial file is kept), or another local file error.
    pub async fn finish(self, replace: bool) -> io::Result<()> {
        self.finish_with_hook((replace, false), || {}).await
    }

    /// Publishes the verified partial file as the destination, discarding all helper files if
    /// publishing fails (for callers that do not support `--resume`).
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::AlreadyExists`] when the destination exists and `replace` is
    /// false, or another local file error.
    pub async fn finish_or_discard(self, replace: bool) -> io::Result<()> {
        self.finish_with_hook((replace, true), || {}).await
    }

    pub(super) async fn finish_with_hook(
        mut self,
        (replace, discard_on_error): (bool, bool),
        before_publish: impl FnOnce() + Send + 'static,
    ) -> io::Result<()> {
        let synced = match self.file.flush().await {
            Ok(()) => self.file.sync_all().await,
            Err(error) => Err(error),
        };
        if let Err(error) = synced {
            if discard_on_error {
                let _discarded = self.discard().await;
            }
            return Err(error);
        }
        let Self {
            name,
            held,
            part,
            sidecar,
            staged,
            file,
            ..
        } = self;
        let file = file.into_std().await;
        tokio::task::spawn_blocking(move || {
            let (helpers, lease) = take_held(&held)?;
            publish_blocking(
                (file, helpers, lease),
                (name, part, sidecar, staged),
                (replace, discard_on_error, before_publish),
            )
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Removes the partial file and its sidecar, for a source that no longer matches.
    ///
    /// # Errors
    /// Returns a local file error.
    pub async fn discard(self) -> io::Result<()> {
        let Self {
            held,
            part,
            sidecar,
            staged,
            file,
            offset,
            identity,
            ..
        } = self;
        drop(file.into_std().await);
        tokio::task::spawn_blocking(move || {
            let (helpers, lease) = take_held(&held)?;
            let needs_sync = offset > 0
                || identity.is_some()
                || matches!(
                    helpers.directory.file_kind(&part)?,
                    Some((regular, len)) if !regular || len > 0
                );
            let result =
                discard_helper_files(&helpers.directory, (&part, &sidecar, &staged), needs_sync);
            lease.release(&helpers.locks);
            if result.is_ok() {
                helpers.tidy();
            }
            result
        })
        .await
        .map_err(io::Error::other)?
    }
}

fn publish_blocking(
    (file, helpers, lease): (std::fs::File, super::Helpers, super::Lease),
    (name, part, sidecar, staged): (
        std::ffi::OsString,
        std::ffi::OsString,
        std::ffi::OsString,
        std::ffi::OsString,
    ),
    (replace, discard_on_error, before_publish): (bool, bool, impl FnOnce()),
) -> io::Result<()> {
    let cleanup = |helpers, lease, part_cleanup| {
        cleanup_after_publish(
            (helpers, lease),
            (&part, &sidecar, &staged),
            (discard_on_error, part_cleanup),
        );
    };
    let hashed = match super::anchor::id_of(&file) {
        Ok(hashed) => hashed,
        Err(error) => {
            drop(file);
            cleanup(helpers, lease, PartCleanup::Remove);
            return Err(error);
        }
    };
    match helpers.parent.0.is_at(&helpers.parent.1) {
        Ok(true) => {}
        Ok(false) => {
            drop(file);
            cleanup(helpers, lease, PartCleanup::Remove);
            return Err(moved());
        }
        Err(error) => {
            drop(file);
            cleanup(helpers, lease, PartCleanup::Remove);
            return Err(error);
        }
    }
    match helpers.directory.names(&part, hashed) {
        Ok(true) => {}
        Ok(false) => {
            drop(file);
            cleanup(helpers, lease, PartCleanup::KeepReplaced);
            return Err(replaced());
        }
        Err(error) => {
            drop(file);
            cleanup(helpers, lease, PartCleanup::KeepAll);
            return Err(error);
        }
    }
    // An open file without delete sharing cannot be renamed on Windows; it is known
    // by its identity from here on.
    drop(file);
    let current_key = match helpers.parent.0.lease_key(&name) {
        Ok(key) => key,
        Err(error) => {
            cleanup(helpers, lease, PartCleanup::Remove);
            return Err(error);
        }
    };
    if !super::same_lease_key(&current_key, lease.key()) {
        cleanup(helpers, lease, PartCleanup::Remove);
        return Err(super::lease::in_progress());
    }
    before_publish();
    #[cfg(windows)]
    let moved = windows::publish((&helpers, &lease), (&part, &name), replace);
    #[cfg(not(windows))]
    let moved = publish_non_windows(&helpers, (&part, name), replace);
    let (unlink_error, published_name) = match moved {
        Ok((NoClobber::Moved, published_name)) => (None, published_name),
        Ok((NoClobber::LinkedSourceRemains(error), published_name)) => {
            (Some(error), published_name)
        }
        Err(error) => {
            cleanup(helpers, lease, PartCleanup::Remove);
            return Err(error);
        }
    };
    let still_ours_cleanup = if unlink_error.is_some() {
        PartCleanup::Remove
    } else {
        PartCleanup::AlreadyRemoved
    };
    match helpers.parent.0.names(&published_name, hashed) {
        Ok(true) => {}
        Ok(false) => {
            // Whatever is there now may not be ours to remove; report it instead.
            cleanup(helpers, lease, still_ours_cleanup);
            return Err(replaced());
        }
        Err(error) => {
            cleanup(helpers, lease, still_ours_cleanup);
            return Err(error);
        }
    }
    #[cfg(unix)]
    if let Err(error) = helpers.parent.0.sync() {
        // Leave the sidecar intact until the destination directory entry is known durable.
        lease.release(&helpers.locks);
        return Err(uncertain_durability(&error));
    }
    if let Some(error) = unlink_error {
        // Destination was published via linkat, but the helper link still points at it.
        // Keep the sidecar intact alongside the non-empty partial file.
        lease.release(&helpers.locks);
        return Err(partial_publish_cleanup_failed(&error));
    }
    finish_helper_cleanup(helpers, lease, (&sidecar, &staged))
}

#[cfg(not(windows))]
fn publish_non_windows(
    helpers: &super::Helpers,
    (part, name): (&std::ffi::OsStr, std::ffi::OsString),
    replace: bool,
) -> io::Result<(NoClobber, std::ffi::OsString)> {
    let to = (&helpers.parent.0, name.as_os_str());
    let outcome = if replace {
        helpers
            .directory
            .rename(part, to)
            .map(|()| NoClobber::Moved)
    } else {
        helpers.directory.rename_no_clobber(part, to)
    };
    outcome.map(|outcome| (outcome, name))
}

fn finish_helper_cleanup(
    helpers: super::Helpers,
    lease: super::Lease,
    (sidecar, staged): (&std::ffi::OsStr, &std::ffi::OsStr),
) -> io::Result<()> {
    #[cfg(unix)]
    if let Err(error) = helpers.directory.sync() {
        // Leave the sidecar intact until the partial file's departure is durable.
        lease.release(&helpers.locks);
        return Err(uncertain_durability(&error));
    }
    if let Err(error) = remove_if_present(&helpers.directory, sidecar)
        .and_then(|()| remove_if_present(&helpers.directory, staged))
    {
        lease.release(&helpers.locks);
        return Err(error);
    }
    #[cfg(unix)]
    if let Err(error) = helpers.directory.sync() {
        lease.release(&helpers.locks);
        return Err(uncertain_durability(&error));
    }
    lease.release(&helpers.locks);
    helpers.tidy();
    Ok(())
}

fn moved() -> io::Error {
    io::Error::other(
        "the destination's directory was moved or replaced during the download; its progress is kept for --resume",
    )
}

fn replaced() -> io::Error {
    io::Error::other("a helper file of this download was replaced; nothing was published")
}

#[cfg(unix)]
fn uncertain_durability(error: &io::Error) -> io::Error {
    io::Error::other(format!(
        "the download was published, but syncing its directory failed so its durability is uncertain: {error}"
    ))
}

fn partial_publish_cleanup_failed(error: &io::Error) -> io::Error {
    io::Error::other(format!(
        "the download was published, but removing its partial file failed: {error}"
    ))
}
