//! Windows-specific download publication: no-clobber first, re-checking the lease key on
//! collision so a late 8.3 alias never overwrites an unleased or reserved entry.

use std::{
    ffi::{OsStr, OsString},
    io,
};

use super::super::{Helpers, Lease, NoClobber, lease, place, same_lease_key};

/// Bounded retries when a colliding entry disappears between no-clobber rename and inspection.
const ATTEMPTS: usize = 4;

fn is_reserved_entry(name: &OsStr) -> bool {
    place::is_private_directory(name) || crate::files::is_windows_reserved(&name.to_string_lossy())
}

fn reserved_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "`{}` is reserved for MA2A downloads; choose another name",
            place::PRIVATE_DIRECTORY
        ),
    )
}

/// Publishes `part` to `name` in `helpers.parent.0`.
///
/// Always tries a no-clobber rename first. On collision (`AlreadyExists` or `PermissionDenied`),
/// inspects whether an entry exists at `name`; if so, resolves its stored name, refuses reserved
/// entries or entries not matching `lease.key()` under Windows Unicode case folding, and replaces
/// only the resolved entry when `replace` is true.
pub(super) fn publish(
    (helpers, lease): (&Helpers, &Lease),
    (part, name): (&OsStr, &OsStr),
    replace: bool,
) -> io::Result<(NoClobber, OsString)> {
    let mut last_error = None;
    for _ in 0..ATTEMPTS {
        match helpers
            .directory
            .rename_no_clobber(part, (&helpers.parent.0, name))
        {
            Ok(moved) => return Ok((moved, name.to_os_string())),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
                ) =>
            {
                if helpers.parent.0.file_kind(name)?.is_none() {
                    if error.kind() == io::ErrorKind::PermissionDenied {
                        return Err(error);
                    }
                    last_error = Some(error);
                    continue;
                }
                let current_key = helpers.parent.0.lease_key(name)?;
                if is_reserved_entry(&current_key) {
                    return Err(reserved_error());
                }
                if !same_lease_key(&current_key, lease.key()) {
                    return Err(lease::in_progress());
                }
                if !replace {
                    return Err(error);
                }
                helpers
                    .directory
                    .rename(part, (&helpers.parent.0, &current_key))?;
                return Ok((NoClobber::Moved, current_key));
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
}

#[cfg(test)]
impl super::super::Partial {
    pub(crate) async fn finish_with_before_publish_hook(
        self,
        replace: bool,
        before_publish: impl FnOnce() + Send + 'static,
    ) -> io::Result<()> {
        self.finish_with_hook((replace, false), before_publish)
            .await
    }
}
