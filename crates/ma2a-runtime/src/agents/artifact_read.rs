//! Bounded reads of one artifact for the local operator, one local API response at a time.

use std::{
    io::{self, Read as _, Seek as _, SeekFrom},
    path::Path,
};

use ma2a_core::service::{AgentTaskId, ArtifactRef, ServiceError};

use super::{AgentManager, convert::hex, tasks::Viewer};

/// Most artifact bytes one read returns, so the encoded chunk fits one local API response.
const MAX_ARTIFACT_READ: usize = 32_768;

impl AgentManager {
    /// Reads up to [`MAX_ARTIFACT_READ`] bytes of one artifact from `offset`, with the revision
    /// the artifact was found at.
    ///
    /// Blobs are named by their BLAKE3, so successive reads of one artifact always observe
    /// the same content; a reader verifies the whole against the returned hash.
    pub(crate) async fn read_artifact(
        &self,
        viewer: Viewer<'_>,
        ((task, name), offset): ((AgentTaskId, &str), u64),
    ) -> Result<(u64, (ArtifactRef, Vec<u8>)), ServiceError> {
        let (revision, details) = self.details_at(viewer, task).await?;
        let artifact = details
            .artifacts
            .into_iter()
            .find(|found| found.name() == name)
            .ok_or(ServiceError::UnknownArtifact)?;
        let remaining = artifact
            .size()
            .checked_sub(offset)
            .ok_or(ServiceError::InvalidInput)?;
        let length = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(MAX_ARTIFACT_READ);
        let blobs = self.blobs();
        let blob_name = hex(artifact.blake3());
        let size = artifact.size();
        let read = tokio::task::spawn_blocking(move || -> io::Result<Vec<u8>> {
            // Walk the canonical blob root without following links at any component, as remote
            // `serve_artifact` does, and open only a regular file of the recorded size without
            // waiting on a FIFO.
            let mut file = open_blob_in(&blobs, &blob_name)?;
            if file.metadata()?.len() != size {
                return Err(io::ErrorKind::InvalidData.into());
            }
            file.seek(SeekFrom::Start(offset))?;
            let mut bytes = vec![0; length];
            file.read_exact(&mut bytes)?;
            Ok(bytes)
        })
        .await
        .map_err(|_| ServiceError::Internal)?;
        // A referenced blob is never collected, so a missing one is a broken store.
        let bytes = read.map_err(|_| ServiceError::Internal)?;
        Ok((revision, (artifact, bytes)))
    }
}

/// Walks the canonical `blobs` root without following links at any component, then opens the
/// regular leaf file `name` without following a link or blocking on a FIFO.
#[cfg(unix)]
fn open_blob_in(blobs: &Path, name: &str) -> io::Result<std::fs::File> {
    use std::path::Component;

    use rustix::fs::{self as at, Mode, OFlags};

    const DIRECTORY: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    const ANCESTOR: OFlags = OFlags::PATH
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    const ANCESTOR: OFlags = DIRECTORY;

    let mut components = blobs.components();
    if components.next() != Some(Component::RootDir) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let parts = components
        .map(|part| match part {
            Component::Normal(segment) => Ok(segment),
            _ => Err(io::Error::from(io::ErrorKind::InvalidInput)),
        })
        .collect::<io::Result<Vec<_>>>()?;
    let dir = if let Some((last, ancestors)) = parts.split_last() {
        let mut dir = at::openat(at::CWD, "/", ANCESTOR, Mode::empty())?;
        for part in ancestors {
            dir = at::openat(&dir, *part, ANCESTOR, Mode::empty())?;
        }
        at::openat(&dir, *last, DIRECTORY, Mode::empty())?
    } else {
        at::openat(at::CWD, "/", DIRECTORY, Mode::empty())?
    };
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = at::openat(&dir, name, flags, Mode::empty())?;
    let status = at::fcntl_getfl(&fd)?;
    at::fcntl_setfl(&fd, status.difference(OFlags::NONBLOCK))?;
    let file = std::fs::File::from(fd);
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::ErrorKind::InvalidInput.into())
    }
}

/// Pins every component of the canonical `blobs` root without following reparse points, then
/// opens the regular leaf file `name` without following a reparse point.
#[cfg(windows)]
fn open_blob_in(blobs: &Path, name: &str) -> io::Result<std::fs::File> {
    use std::{
        os::windows::fs::{MetadataExt as _, OpenOptionsExt as _},
        path::{Component, PathBuf},
    };

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
    };

    let pin = |path: &Path| -> io::Result<std::fs::File> {
        let handle = std::fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let metadata = handle.metadata()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(handle)
    };

    let mut components = blobs.components();
    let Some(prefix @ Component::Prefix(_)) = components.next() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if components.next() != Some(Component::RootDir) {
        return Err(io::ErrorKind::InvalidInput.into());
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
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    let root_pin = if ancestors.is_empty() {
        Some(pin(&current)?)
    } else {
        None
    };
    let dir = ancestors
        .last()
        .or(root_pin.as_ref())
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let resolved = ma2a_services::windows_files::final_path(dir)?;
    let file = super::artifacts::open_blob(&resolved.join(name))?;
    drop(root_pin);
    drop(ancestors);
    Ok(file)
}
