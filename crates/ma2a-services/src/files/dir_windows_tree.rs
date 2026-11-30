//! Recursive directory removal on Windows, walking one entry at a time.

use std::{ffi::OsStr, ops::ControlFlow, sync::Arc};

use ma2a_core::service::ServiceError;

use super::{Directory, WalkChild};
use crate::{client::resume::is_private_directory, files::stop::Stop, fs_error};

impl Directory {
    /// Removes a directory tree one entry at a time; a reparse point inside it, such as a
    /// junction or a directory link, is removed itself and never entered.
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
        self.remove_tree_inner((name, true), (stop, depth))
    }

    fn open_walk_child(&self, name: &str, check_reserved: bool) -> Result<Self, ServiceError> {
        if check_reserved {
            return self.child(name);
        }
        let handle = super::pin(&self.at(name))?;
        let path = fs_error::map(crate::windows_files::final_path(&handle))?;
        if path.file_name().is_some_and(is_private_directory) {
            return Err(ServiceError::NotEmpty);
        }
        let mut held = self.held.clone();
        held.push(Arc::new(handle));
        Ok(Self { path, held })
    }

    fn remove_tree_inner(
        &self,
        (name, check_reserved): (&str, bool),
        (stop, depth): (&Stop, usize),
    ) -> Result<(), ServiceError> {
        // Repeat passes while a pass removes at least one entry: non-NTFS volumes whose
        // enumeration cookies shift on unlink can skip entries in a single pass.
        loop {
            if stop.is_set() {
                return Err(ServiceError::Cancelled);
            }
            let directory = self.open_walk_child(name, check_reserved)?;
            let mut removed_any = false;
            let mut outcome = Ok(());
            fs_error::map(directory.for_each_name(|child| {
                if stop.is_set() {
                    outcome = Err(ServiceError::Cancelled);
                    return ControlFlow::Break(());
                }
                // A name that is not valid Unicode cannot be addressed remotely; it keeps the
                // directory non-empty, as on Unix.
                let Some(child) = child else {
                    return ControlFlow::Continue(());
                };
                if child == "." || child == ".." || is_private_directory(OsStr::new(child)) {
                    return ControlFlow::Continue(());
                }
                let entry_result = match directory.walk_child(child) {
                    // A subdirectory left non-empty by a kept download does not stop its siblings.
                    Ok(Some(WalkChild::Directory)) => {
                        let Some(below) = depth.checked_sub(1) else {
                            return ControlFlow::Continue(());
                        };
                        match directory.remove_tree_inner((child, false), (stop, below)) {
                            Ok(()) => {
                                removed_any = true;
                                Ok(())
                            }
                            Err(ServiceError::NotEmpty) => Ok(()),
                            Err(error) => Err(error),
                        }
                    }
                    Ok(Some(WalkChild::Leaf)) => {
                        let removed = fs_error::map(directory.remove_entry(child));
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
            // The pin denies deletion, so it is released before the directory itself goes.
            drop(directory);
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
