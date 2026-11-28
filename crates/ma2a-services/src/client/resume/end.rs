//! How a download ends: its verified partial file is published, or everything is discarded.

use std::{ffi::OsStr, io};

use tokio::io::AsyncWriteExt as _;

use super::{Partial, anchor::Anchor, remove_if_present, take_held};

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
        self.finish_inner(replace, false).await
    }

    /// Publishes the verified partial file as the destination, discarding all helper files if
    /// publishing fails (for callers that do not support `--resume`).
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::AlreadyExists`] when the destination exists and `replace` is
    /// false, or another local file error.
    pub async fn finish_or_discard(self, replace: bool) -> io::Result<()> {
        self.finish_inner(replace, true).await
    }

    async fn finish_inner(mut self, replace: bool, discard_on_error: bool) -> io::Result<()> {
        if let Err(error) = self.file.flush().await {
            if discard_on_error {
                let _discarded = self.discard().await;
            }
            return Err(error);
        }
        if let Err(error) = self.file.sync_all().await {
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
                (replace, discard_on_error),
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

#[derive(Clone, Copy)]
enum PartCleanup {
    Remove,
    AlreadyRemoved,
    KeepReplaced,
    KeepAll,
}

/// Removes helper files, keeping the sidecar intact until any non-empty partial file is
/// durably gone from the helper directory so a crash or error never orphans it.
fn discard_helper_files(
    directory: &Anchor,
    (part, sidecar, staged): (&OsStr, &OsStr, &OsStr),
    #[cfg_attr(
        not(unix),
        expect(
            unused_variables,
            reason = "directory sync between unlinks is unix-only"
        )
    )]
    sync_before_sidecar: bool,
) -> io::Result<()> {
    remove_if_present(directory, part)?;
    #[cfg(unix)]
    if sync_before_sidecar {
        directory.sync()?;
    }
    remove_if_present(directory, sidecar)?;
    remove_if_present(directory, staged)
}

fn cleanup_after_publish(
    (helpers, lease): (super::Helpers, super::Lease),
    (part, sidecar, staged): (&OsStr, &OsStr, &OsStr),
    (discard_on_error, part_cleanup): (bool, PartCleanup),
) {
    if discard_on_error {
        match part_cleanup {
            PartCleanup::Remove => {
                let _cleaned =
                    discard_helper_files(&helpers.directory, (part, sidecar, staged), true);
            }
            PartCleanup::AlreadyRemoved => {
                #[cfg(unix)]
                let synced = helpers.directory.sync().is_ok();
                #[cfg(not(unix))]
                let synced = true;
                if synced {
                    let _removed = remove_if_present(&helpers.directory, sidecar);
                }
                let _removed = remove_if_present(&helpers.directory, staged);
            }
            PartCleanup::KeepReplaced => {
                let _removed = remove_if_present(&helpers.directory, sidecar);
                let _removed = remove_if_present(&helpers.directory, staged);
            }
            PartCleanup::KeepAll => {}
        }
    }
    lease.release(&helpers.locks);
    if discard_on_error {
        helpers.tidy();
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
    (replace, discard_on_error): (bool, bool),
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
    let to = (&helpers.parent.0, name.as_os_str());
    let published = if replace {
        helpers.directory.rename(&part, to)
    } else {
        helpers.directory.rename_no_clobber(&part, to)
    };
    if let Err(error) = published {
        cleanup(helpers, lease, PartCleanup::Remove);
        return Err(error);
    }
    match helpers.parent.0.names(&name, hashed) {
        Ok(true) => {}
        Ok(false) => {
            // Whatever is there now may not be ours to remove; report it instead.
            cleanup(helpers, lease, PartCleanup::AlreadyRemoved);
            return Err(replaced());
        }
        Err(error) => {
            cleanup(helpers, lease, PartCleanup::AlreadyRemoved);
            return Err(error);
        }
    }
    #[cfg(unix)]
    if let Err(error) = helpers.parent.0.sync() {
        // Leave the sidecar intact until the destination directory entry is known durable.
        lease.release(&helpers.locks);
        return Err(uncertain_durability(&error));
    }
    #[cfg(unix)]
    if let Err(error) = helpers.directory.sync() {
        // Leave the sidecar intact until the partial file's departure is durable.
        lease.release(&helpers.locks);
        return Err(uncertain_durability(&error));
    }
    if let Err(error) = remove_if_present(&helpers.directory, &sidecar)
        .and_then(|()| remove_if_present(&helpers.directory, &staged))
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
