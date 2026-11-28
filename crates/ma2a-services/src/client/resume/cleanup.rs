//! Helper-file cleanup after discarding or failing to publish a partial download.

use std::{ffi::OsStr, io};

use super::{Helpers, Lease, anchor::Anchor, remove_if_present};

#[derive(Clone, Copy)]
pub(super) enum PartCleanup {
    Remove,
    AlreadyRemoved,
    KeepReplaced,
    KeepAll,
}

/// Removes helper files, keeping the sidecar intact until any non-empty partial file is
/// durably gone from the helper directory so a crash or error never orphans it.
pub(super) fn discard_helper_files(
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

pub(super) fn cleanup_after_publish(
    (helpers, lease): (Helpers, Lease),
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
