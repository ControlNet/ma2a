//! Recursive directory removal on Windows, preserving directory identity across passes.

use std::{
    fs::OpenOptions,
    ops::ControlFlow,
    os::windows::fs::{MetadataExt as _, OpenOptionsExt as _},
};

use ma2a_core::service::{FileKind, ServiceError};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use super::{Directory, ListNames};
use crate::{
    client::resume::is_private_directory, files::stop::Stop, fs_error, windows_files::FileId,
};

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
        self.remove_tree_inner((name, None), ((stop, depth), list))
    }

    #[cfg(test)]
    pub(super) fn remove_tree_with_on_release(
        &self,
        (name, on_release): (&str, &mut dyn FnMut()),
        ((stop, depth), list): ((&Stop, usize), &ListNames<'_>),
    ) -> Result<(), ServiceError> {
        self.remove_tree_inner((name, Some(on_release)), ((stop, depth), list))
    }

    fn remove_verified_dir(&self, name: &str, expected_id: FileId) -> Result<(), ServiceError> {
        let file = fs_error::map(
            OpenOptions::new()
                .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | DELETE)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.at(name)),
        )?;
        let metadata = fs_error::map(file.metadata())?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(ServiceError::SymlinkRefused);
        }
        if !metadata.is_dir() {
            return Err(ServiceError::NotADirectory);
        }
        if fs_error::map(crate::windows_files::file_id(&file))? != expected_id {
            return Err(ServiceError::NotFound);
        }
        fs_error::map(crate::windows_files::mark_delete_on_close(&file))?;
        drop(file);
        Ok(())
    }

    fn remove_tree_inner(
        &self,
        (name, mut on_release): (&str, Option<&mut dyn FnMut()>),
        ((stop, depth), list): ((&Stop, usize), &ListNames<'_>),
    ) -> Result<(), ServiceError> {
        let mut expected_id = None;
        // Repeat passes while a pass removes at least one entry: non-NTFS volumes whose
        // enumeration cookies shift on unlink can skip entries in a single pass.
        loop {
            if stop.is_set() {
                return Err(ServiceError::Cancelled);
            }
            // Refuses a reparse point, and pins the directory while its entries are removed.
            let directory = self.child(name)?;
            let id = directory.id()?;
            match expected_id {
                None => expected_id = Some(id),
                Some(expected) if id != expected => return Err(ServiceError::NotFound),
                Some(_) => {}
            }
            let mut removed_any = false;
            let mut outcome = Ok(());
            fs_error::map(list(&directory, &mut |child| {
                if stop.is_set() {
                    outcome = Err(ServiceError::Cancelled);
                    return ControlFlow::Break(());
                }
                // A name that is not valid Unicode cannot be addressed remotely; it keeps the
                // directory non-empty, as on Unix.
                let Some(child) = child else {
                    return ControlFlow::Continue(());
                };
                if child == "."
                    || child == ".."
                    || is_private_directory(std::ffi::OsStr::new(child))
                {
                    return ControlFlow::Continue(());
                }
                let entry_result = match directory.entry_raw(child) {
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
            // The pin denies deletion, so it is released before opening the verified delete handle.
            drop(directory);
            if let Some(hook) = on_release.as_deref_mut() {
                hook();
            }
            if stop.is_set() {
                return Err(ServiceError::Cancelled);
            }
            match self.remove_verified_dir(name, id) {
                Err(ServiceError::NotEmpty) if removed_any => {}
                result => return result,
            }
        }
    }
}
