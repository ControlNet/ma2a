//! Directory handles on Windows: every verified ancestor stays open without delete sharing.
//!
//! Windows cannot rename or delete a directory while a handle open to list it does not share
//! deletion (see [`crate::windows_files::pin`]). Holding every ancestor from the root down for
//! the whole operation therefore pins the path: nothing can swap an ancestor for a reparse
//! point mid-operation.
//! Each handle is opened on the entry itself (`FILE_FLAG_OPEN_REPARSE_POINT`) and refused when
//! it is a reparse point.

use std::{
    fs::{self, File, OpenOptions},
    io,
    ops::ControlFlow,
    os::windows::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use ma2a_core::service::ServiceError;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE,
};

use super::{entry::Entry, resolve::is_reserved_os_name};
use crate::fs_error;

type NameVisit<'a> = dyn FnMut(Option<&str>) -> ControlFlow<()> + 'a;
pub(super) type ListNames<'a> = dyn Fn(&Directory, &mut NameVisit<'_>) -> io::Result<()> + 'a;

#[path = "dir_windows_tree.rs"]
mod tree;

/// How recursive removal treats one enumerated child entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WalkChild {
    Directory,
    Leaf,
}

/// Classifies an enumerated child by its raw Windows file attributes: any reparse point,
/// regardless of tag, is handled as a non-traversing leaf.
pub(super) const fn classify_walk_child(attributes: u32) -> WalkChild {
    if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 && attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
    {
        WalkChild::Directory
    } else {
        WalkChild::Leaf
    }
}

/// One pinned directory inside an exported root.
#[derive(Clone, Debug)]
pub(crate) struct Directory {
    path: PathBuf,
    held: Vec<Arc<File>>,
}

/// Opens `path` itself, sharing reads and writes but never deletion or renaming.
fn pin(path: &Path) -> Result<File, ServiceError> {
    let handle = fs_error::map(crate::windows_files::pin(
        path,
        FILE_FLAG_OPEN_REPARSE_POINT,
    ))?;
    let metadata = fs_error::map(handle.metadata())?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(ServiceError::SymlinkRefused);
    }
    if !metadata.is_dir() {
        return Err(ServiceError::NotADirectory);
    }
    Ok(handle)
}

pub(super) fn reject_reserved_handle(handle: &File) -> Result<PathBuf, ServiceError> {
    let resolved = fs_error::map(crate::windows_files::final_path(handle))?;
    if resolved.file_name().is_some_and(is_reserved_os_name) {
        return Err(ServiceError::InvalidPath);
    }
    Ok(resolved)
}

impl Directory {
    /// Opens the canonical root directory recorded at exposure time without following a link,
    /// junction, or other reparse point at any component.
    pub(crate) fn open_root(path: &Path) -> Result<Self, ServiceError> {
        let mut components = path.components();
        let Some(prefix @ Component::Prefix(_)) = components.next() else {
            return Err(ServiceError::InvalidPath);
        };
        if components.next() != Some(Component::RootDir) {
            return Err(ServiceError::InvalidPath);
        }
        let mut current = PathBuf::new();
        current.push(prefix);
        current.push(Component::RootDir);
        let mut ancestors = Vec::new();
        for component in components {
            match component {
                Component::Normal(part) => {
                    current.push(part);
                    ancestors.push(pin(&current)?);
                }
                _ => return Err(ServiceError::InvalidPath),
            }
        }
        let handle = match ancestors.pop() {
            Some(handle) => handle,
            None => pin(&current)?,
        };
        let resolved = fs_error::map(crate::windows_files::final_path(&handle))?;
        Ok(Self {
            path: resolved,
            held: vec![Arc::new(handle)],
        })
    }

    /// Opens and pins a child directory, refusing a reparse point or reserved resolved name.
    pub(crate) fn child(&self, name: &str) -> Result<Self, ServiceError> {
        let handle = pin(&self.at(name))?;
        let path = reject_reserved_handle(&handle)?;
        let mut held = self.held.clone();
        held.push(Arc::new(handle));
        Ok(Self { path, held })
    }

    /// Returns the logical path of this directory.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn at(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    /// Returns metadata of the directory itself.
    pub(crate) fn itself(&self) -> Result<Entry, ServiceError> {
        Ok(Entry::from_metadata(&fs_error::map(fs::metadata(
            &self.path,
        ))?))
    }

    fn open_entry(&self, name: &str) -> Result<Option<(Entry, PathBuf)>, ServiceError> {
        let opened = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.at(name));
        let handle = match opened {
            Ok(handle) => handle,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(fs_error::service_error(&error)),
        };
        let resolved = reject_reserved_handle(&handle)?;
        let entry = Entry::from_metadata(&fs_error::map(handle.metadata())?);
        Ok(Some((entry, resolved)))
    }

    /// Returns metadata of one child without following it, or `None` when absent.
    ///
    /// Refuses entries whose actual resolved name on disk is reserved (such as an 8.3 alias).
    pub(crate) fn entry(&self, name: &str) -> Result<Option<Entry>, ServiceError> {
        Ok(self.open_entry(name)?.map(|(entry, _)| entry))
    }

    /// Returns metadata and resolved on-disk name of one child, refusing reserved entries.
    pub(crate) fn entry_resolved(
        &self,
        name: &str,
    ) -> Result<Option<(Entry, String)>, ServiceError> {
        let Some((entry, resolved)) = self.open_entry(name)? else {
            return Ok(None);
        };
        let name = resolved
            .file_name()
            .and_then(|file| file.to_str())
            .ok_or(ServiceError::InvalidPath)?
            .to_owned();
        Ok(Some((entry, name)))
    }

    pub(super) fn walk_child(&self, name: &str) -> Result<Option<WalkChild>, ServiceError> {
        match fs::symlink_metadata(self.at(name)) {
            Ok(metadata) => Ok(Some(classify_walk_child(metadata.file_attributes()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(fs_error::service_error(&error)),
        }
    }

    /// Visits every child name; names that are not valid Unicode are passed as `None`.
    /// Visits every entry name until `visit` breaks.
    pub(crate) fn for_each_name(
        &self,
        mut visit: impl FnMut(Option<&str>) -> ControlFlow<()>,
    ) -> io::Result<()> {
        for child in fs::read_dir(&self.path)? {
            if visit(child?.file_name().to_str()).is_break() {
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn mkdir(&self, name: &str) -> io::Result<()> {
        fs::create_dir(self.at(name))
    }

    pub(crate) fn remove_file(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.at(name))
    }

    /// Removes a non-directory entry; a directory symbolic link or junction is removed as a
    /// directory. Any other refusal, such as one from an ACL that denies deletion, is reported
    /// as it is.
    pub(crate) fn remove_entry(&self, name: &str) -> io::Result<()> {
        match fs::remove_file(self.at(name)) {
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    && fs::symlink_metadata(self.at(name)).is_ok_and(|entry| {
                        entry.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
                    }) =>
            {
                fs::remove_dir(self.at(name))
            }
            result => result,
        }
    }

    /// Renames `from` in this directory to `to`, replacing an existing destination.
    pub(crate) fn rename(&self, from: &str, (to, name): (&Self, &str)) -> io::Result<()> {
        fs::rename(self.at(from), to.at(name))
    }

    /// Renames `from` to `to`, failing with `already_exists` instead of replacing it.
    pub(crate) fn rename_no_clobber(
        &self,
        from: &str,
        (to, name): (&Self, &str),
    ) -> Result<(), ServiceError> {
        super::rename_windows::no_clobber(&self.at(from), &to.at(name))
    }

    /// Links `from` under the new name `to` in this directory.
    pub(crate) fn hard_link(&self, from: &str, to: &str) -> io::Result<()> {
        fs::hard_link(self.at(from), self.at(to))
    }

    /// Opens an existing child for reading without following a reparse point or reserved name.
    pub(crate) fn open_file(&self, name: &str) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.at(name))?;
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || reject_reserved_handle(&file).is_err()
        {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        Ok(file)
    }

    /// Creates a child file exclusively; an existing entry or link is never reused.
    pub(crate) fn create_new(&self, name: &str) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.at(name))
    }

    /// Windows commits directory entries with the operation itself.
    #[expect(
        clippy::unused_self,
        reason = "the Unix counterpart syncs this directory's handle"
    )]
    pub(crate) const fn sync(&self) {}
}

#[path = "dir_windows_publish.rs"]
mod publish;

#[cfg(test)]
#[path = "dir_windows_tests.rs"]
mod tests;
