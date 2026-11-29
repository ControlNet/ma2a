use std::{
    io,
    os::windows::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};

use ma2a_agent::protocol::ToolError;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
    FILE_SHARE_WRITE, READ_CONTROL,
};

use super::{components, local, outside};

pub(super) fn destination_with_hook(
    workspace: &Path,
    relative: &str,
    on_parent: &mut impl FnMut(&Path) -> io::Result<()>,
) -> Result<PathBuf, ToolError> {
    destination_parent_with_hook(workspace, relative, on_parent).map(|(path, _)| path)
}

pub(super) fn destination_parent_with_hook(
    workspace: &Path,
    relative: &str,
    on_parent: &mut impl FnMut(&Path) -> io::Result<()>,
) -> Result<(PathBuf, std::fs::File), ToolError> {
    let parts = components(relative)?;
    let (name, parents) = parts.split_last().ok_or_else(outside)?;
    let (root_pin, mut current_dir) =
        ma2a_services::windows_files::pin_directory(workspace).map_err(|error| local(&error))?;
    let mut held = vec![root_pin];
    for part in parents {
        current_dir.push(part);
        match std::fs::create_dir(&current_dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(local(&error)),
        }
        let (pin, resolved) = pin_child_dir(&current_dir)?;
        current_dir = resolved;
        held.push(pin);
        on_parent(&current_dir).map_err(|error| local(&error))?;
    }
    if ma2a_services::windows_files::actual_entry_name(&current_dir, std::ffi::OsStr::new(name))
        .map_err(|error| local(&error))?
        .is_some_and(|actual| is_reserved_name(&actual))
    {
        return Err(outside());
    }
    let target_real = current_dir.join(name);
    let is_dir = std::fs::symlink_metadata(&target_real).is_ok_and(|metadata| {
        metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
    });
    let parent_pin = held.pop().ok_or_else(outside)?;
    drop(held);
    if is_dir {
        return Err(ToolError::new(
            "invalid_tool",
            "the destination is a directory",
        ));
    }
    Ok((target_real, parent_pin))
}

fn is_reserved_name(name: &std::ffi::OsStr) -> bool {
    ma2a_services::client::resume::is_private_directory(name)
        || ma2a_services::files::is_windows_reserved(&name.to_string_lossy())
}

fn pin_child_dir(path: &Path) -> Result<(std::fs::File, PathBuf), ToolError> {
    let handle = std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| {
            if std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_dir()) {
                outside()
            } else {
                local(&error)
            }
        })?;
    let metadata = handle.metadata().map_err(|error| local(&error))?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_dir() {
        return Err(outside());
    }
    let resolved =
        ma2a_services::windows_files::final_path(&handle).map_err(|error| local(&error))?;
    if resolved.file_name().is_some_and(is_reserved_name) {
        return Err(outside());
    }
    Ok((handle, resolved))
}
