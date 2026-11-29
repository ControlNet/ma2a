//! Workspace paths: relative, and never resolving outside the instance workspace.

use std::{
    io,
    path::{Component, Path, PathBuf},
};

use ma2a_agent::protocol::ToolError;

fn outside() -> ToolError {
    ToolError::new(
        "invalid_tool",
        "workspace paths are relative and stay inside the workspace",
    )
}

/// Returns the normal components of a relative path, refusing every other kind.
fn components(relative: &str) -> Result<Vec<&str>, ToolError> {
    let path = Path::new(relative);
    let parts: Vec<&str> = path
        .components()
        .map(|component| match component {
            Component::Normal(part) => part.to_str().ok_or_else(outside),
            _ => Err(outside()),
        })
        .collect::<Result<_, _>>()?;
    if parts.is_empty()
        || relative.contains('\\')
        || parts.iter().any(|part| {
            part.contains(':')
                || part.ends_with(['.', ' '])
                || ma2a_services::files::is_windows_reserved(part)
                || ma2a_services::client::resume::is_private_directory(std::ffi::OsStr::new(part))
        })
    {
        return Err(outside());
    }
    Ok(parts)
}

/// Opens an existing regular file for reading; links may be followed only within the workspace,
/// and never into a download's private directory.
///
/// The path is resolved again once the file is open, and the open file must be the one it then
/// names: a directory swapped on the way between the check and the open is refused.
pub(super) fn existing(workspace: &Path, relative: &str) -> Result<std::fs::File, ToolError> {
    let path = components(relative)?
        .into_iter()
        .fold(workspace.to_path_buf(), |path, part| path.join(part));
    let root = std::fs::canonicalize(workspace).map_err(|error| local(&error))?;
    let resolved = inside(&root, &path)?;
    // Only a regular file is read: a FIFO or device could block its reader forever.
    let file = crate::agents::artifacts::open_regular(&resolved).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidInput {
            ToolError::new("invalid_tool", "the path names no regular file")
        } else {
            local(&error)
        }
    })?;
    if !same_file(&file, &inside(&root, &path)?).map_err(|error| local(&error))? {
        return Err(outside());
    }
    Ok(file)
}

/// Resolves `path` and requires the result inside `root`, outside every private directory.
fn inside(root: &Path, path: &Path) -> Result<PathBuf, ToolError> {
    let resolved = std::fs::canonicalize(path).map_err(|error| local(&error))?;
    let relative = resolved.strip_prefix(root).map_err(|_| outside())?;
    if relative.components().any(|component| {
        matches!(component, Component::Normal(part)
            if ma2a_services::client::resume::is_private_directory(part))
    }) {
        return Err(outside());
    }
    Ok(resolved)
}

/// Whether the open `file` is the file `path` names now.
fn same_file(file: &std::fs::File, path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let (held, named) = (file.metadata()?, std::fs::metadata(path)?);
        Ok((held.dev(), held.ino()) == (named.dev(), named.ino()))
    }
    #[cfg(windows)]
    {
        let named = crate::agents::artifacts::open_regular(path)?;
        Ok(ma2a_services::windows_files::file_id(file)?
            == ma2a_services::windows_files::file_id(&named)?)
    }
}

/// Resolves a destination on a blocking worker so directory creation and Unix directory syncs
/// never stall the async runtime.
pub(super) async fn prepare_destination(
    workspace: &Path,
    relative: &str,
) -> Result<PathBuf, ToolError> {
    let workspace = workspace.to_path_buf();
    let relative = relative.to_owned();
    tokio::task::spawn_blocking(move || destination(&workspace, &relative))
        .await
        .map_err(|error| local(&io::Error::other(error)))?
}

/// Resolves a destination, creating its parent directories; no directory on the way may be
/// a symlink, so nothing written can land outside the workspace.
pub(super) fn destination(workspace: &Path, relative: &str) -> Result<PathBuf, ToolError> {
    #[cfg(unix)]
    {
        destination_with_sync(workspace, relative, &mut |_, fd| Ok(rustix::fs::fsync(fd)?))
            .map(|(path, _)| path)
    }
    #[cfg(windows)]
    {
        windows::destination_with_hook(workspace, relative, &mut |_| Ok(()))
    }
    #[cfg(not(any(unix, windows)))]
    {
        destination_plain(workspace, relative)
    }
}

/// Resolves a destination without following links and returns an open handle to the verified
/// parent directory when the platform supports directory handles.
pub(super) fn destination_parent(
    workspace: &Path,
    relative: &str,
) -> Result<Option<std::fs::File>, ToolError> {
    #[cfg(unix)]
    {
        destination_with_sync(workspace, relative, &mut |_, fd| Ok(rustix::fs::fsync(fd)?))
            .map(|(_, parent)| Some(parent))
    }
    #[cfg(windows)]
    {
        windows::destination_parent_with_hook(workspace, relative, &mut |_| Ok(()))
            .map(|(_, parent)| Some(parent))
    }
    #[cfg(not(any(unix, windows)))]
    {
        destination_plain(workspace, relative).map(|_| None)
    }
}

#[cfg(unix)]
fn destination_with_sync(
    workspace: &Path,
    relative: &str,
    sync_dir: &mut impl FnMut(&Path, &std::os::fd::OwnedFd) -> io::Result<()>,
) -> Result<(PathBuf, std::fs::File), ToolError> {
    use rustix::{
        fs::{self as at, AtFlags, FileType, Mode, OFlags},
        io::Errno,
    };

    let parts = components(relative)?;
    let (name, parents) = parts.split_last().ok_or_else(outside)?;
    let open_root = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let open_child = open_root | OFlags::NOFOLLOW;
    let mode = Mode::RWXU | Mode::RWXG | Mode::RWXO;
    let mut path = workspace.to_path_buf();
    let mut dir = at::openat(at::CWD, workspace, open_root, Mode::empty())
        .map_err(|errno| local(&io::Error::from(errno)))?;
    for part in parents {
        match at::mkdirat(&dir, *part, mode) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(errno) => return Err(local(&io::Error::from(errno))),
        }
        let child = match at::openat(&dir, *part, open_child, Mode::empty()) {
            Ok(child) => child,
            Err(errno) => {
                return Err(match at::statat(&dir, *part, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stat) if !FileType::from_raw_mode(stat.st_mode).is_dir() => outside(),
                    _ => local(&io::Error::from(errno)),
                });
            }
        };
        // Sync each parent directory after creating/verifying its child so newly created
        // parent entries are durable before any file published beneath them reports success.
        sync_dir(&path, &dir).map_err(|error| local(&error))?;
        dir = child;
        path.push(part);
    }
    let target = path.join(name);
    if at::statat(&dir, *name, AtFlags::SYMLINK_NOFOLLOW)
        .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode).is_dir())
    {
        return Err(ToolError::new(
            "invalid_tool",
            "the destination is a directory",
        ));
    }
    Ok((target, std::fs::File::from(dir)))
}

#[cfg(windows)]
#[path = "workspace_windows.rs"]
mod windows;

#[cfg(not(any(unix, windows)))]
fn destination_plain(workspace: &Path, relative: &str) -> Result<PathBuf, ToolError> {
    let parts = components(relative)?;
    let (name, parents) = parts.split_last().ok_or_else(outside)?;
    let mut path = workspace.to_path_buf();
    for part in parents {
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(outside()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match std::fs::create_dir(&path) {
                    Ok(()) => {}
                    // A concurrent call created it first; it must still be a directory.
                    Err(error)
                        if error.kind() == io::ErrorKind::AlreadyExists
                            && std::fs::symlink_metadata(&path)
                                .is_ok_and(|found| found.is_dir()) => {}
                    Err(error) => return Err(local(&error)),
                }
            }
            Err(error) => return Err(local(&error)),
        }
    }
    let target = path.join(name);
    if std::fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(ToolError::new(
            "invalid_tool",
            "the destination is a directory",
        ));
    }
    Ok(target)
}

/// Returns the error of one local file operation.
pub(super) fn local(error: &io::Error) -> ToolError {
    let code = match error.kind() {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::PermissionDenied => "permission_denied",
        _ => "local_io",
    };
    ToolError::new(code, error.to_string())
}

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod tests;
