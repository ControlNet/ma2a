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
            let part = std::ffi::OsStr::new(part);
            ma2a_services::client::resume::is_invalid_windows_component(part)
                || ma2a_services::client::resume::is_private_directory(part)
        })
    {
        return Err(outside());
    }
    Ok(parts)
}

/// Opens an existing regular file for reading; links may be followed only within the workspace,
/// and never into a download's private directory.
pub(super) fn existing(workspace: &Path, relative: &str) -> Result<std::fs::File, ToolError> {
    let path = components(relative)?
        .into_iter()
        .fold(workspace.to_path_buf(), |path, part| path.join(part));
    let root = std::fs::canonicalize(workspace).map_err(|error| local(&error))?;
    let resolved = inside(&root, &path)?;
    // Only a regular file is read: a FIFO or device could block its reader forever.
    crate::agents::artifacts::open_regular(&resolved).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidInput {
            ToolError::new("invalid_tool", "the path names no regular file")
        } else {
            local(&error)
        }
    })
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

/// Resolves a destination on a blocking worker so directory creation never stalls the async
/// runtime.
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

/// Resolves a destination inside the workspace, creating missing parent directories and refusing
/// a parent that resolves outside the workspace or a directory leaf.
pub(super) fn destination(workspace: &Path, relative: &str) -> Result<PathBuf, ToolError> {
    let parts = components(relative)?;
    let (name, parents) = parts.split_last().ok_or_else(outside)?;
    let root = std::fs::canonicalize(workspace).map_err(|error| local(&error))?;
    let mut parent = workspace.to_path_buf();
    for part in parents {
        parent.push(part);
        if std::fs::symlink_metadata(&parent).is_ok() {
            if !inside(&root, &parent)?.is_dir() {
                return Err(outside());
            }
        } else if let Err(error) = std::fs::create_dir(&parent)
            && error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(local(&error));
        }
    }
    let resolved_parent = inside(&root, &parent)?;
    if !resolved_parent.is_dir() {
        return Err(outside());
    }
    let target = resolved_parent.join(name);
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
