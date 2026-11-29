//! Recursive directory removal on Unix, walking one entry at a time through held directory handles.

use std::{ffi::OsStr, ops::ControlFlow};

use ma2a_core::service::{FileKind, ServiceError};

use super::{Directory, ListNames};
use crate::{client::resume::is_private_directory, files::stop::Stop, fs_error};

impl Directory {
    /// Removes a directory tree; links inside it are removed, never followed.
    ///
    /// A download's private directory inside the tree is kept with everything in it, so its
    /// progress survives; the directories above it then stay too, and the removal ends with
    /// `not_empty` after removing everything else.
    ///
    /// Only `depth` levels of directories below `name` are entered; anything deeper is kept, as
    /// a kept download is, so the work and handles one removal holds stay bounded.
    pub(crate) fn remove_tree(
        &self,
        name: &str,
        (stop, depth): (&Stop, usize),
    ) -> Result<(), ServiceError> {
        self.remove_tree_with(
            name,
            ((stop, depth), &|dir, visit| dir.for_each_name(visit)),
        )
    }

    pub(super) fn remove_tree_with(
        &self,
        name: &str,
        ((stop, depth), list): ((&Stop, usize), &ListNames<'_>),
    ) -> Result<(), ServiceError> {
        let directory = self.child(name)?;
        // Repeat passes while a pass removes at least one entry: filesystems whose directory
        // cookies shift on unlink (APFS, FAT, some FUSE mounts) can skip entries in a single pass.
        loop {
            if stop.is_set() {
                return Err(ServiceError::Cancelled);
            }
            let mut removed_any = false;
            let mut outcome = Ok(());
            // Entries are removed while the directory is read, so memory stays bounded.
            fs_error::map(list(&directory, &mut |child| {
                if stop.is_set() {
                    outcome = Err(ServiceError::Cancelled);
                    return ControlFlow::Break(());
                }
                // A non-UTF-8 name cannot be addressed remotely; it keeps the directory non-empty.
                let Some(child) = child else {
                    return ControlFlow::Continue(());
                };
                if child == "." || child == ".." || is_private_directory(OsStr::new(child)) {
                    return ControlFlow::Continue(());
                }
                let entry_result = match directory.entry(child) {
                    // A subdirectory left non-empty by a kept download does not stop its siblings.
                    Ok(Some(entry)) if entry.kind == FileKind::Directory => {
                        let Some(below) = depth.checked_sub(1) else {
                            return ControlFlow::Continue(());
                        };
                        match directory.remove_tree_with(child, ((stop, below), list)) {
                            Ok(()) => {
                                removed_any = true;
                                Ok(())
                            }
                            Err(ServiceError::NotEmpty) => Ok(()),
                            Err(error) => Err(error),
                        }
                    }
                    Ok(Some(_)) => {
                        let removed = fs_error::map(directory.remove_file(child));
                        if removed.is_ok() {
                            removed_any = true;
                            stop.step(child);
                        }
                        removed
                    }
                    Ok(None) => Ok(()),
                    Err(error) => Err(error),
                };
                if let Err(error) = entry_result {
                    outcome = Err(error);
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            }))?;
            outcome?;
            if stop.is_set() {
                return Err(ServiceError::Cancelled);
            }
            match fs_error::map(self.remove_dir(name)) {
                Err(ServiceError::NotEmpty) if removed_any => {}
                result => return result,
            }
        }
    }
}
