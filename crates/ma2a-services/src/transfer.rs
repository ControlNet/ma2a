//! Target-side Transfer v1: BLAKE3-verified downloads and staged, verified uploads.

mod download;
mod upload;
mod upload_staging;

use std::{future::Future, path::PathBuf};

use ma2a_core::{
    RequestId,
    service::{ContentIdentity, RemotePath, ServiceError, TransferRequest, TransferResource},
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::{FrameReader, FrameWriter, files::TempFile, reply, report::OperationReport};

/// Holds a `TempFile` across awaits so a dropped future leaves the stage for journal recovery
/// instead of unlinking synchronously on a Tokio worker.
struct StagedFile(Option<TempFile>);

impl StagedFile {
    const fn new(file: TempFile) -> Self {
        Self(Some(file))
    }

    fn into_inner(mut self) -> Option<TempFile> {
        self.0.take()
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Some(file) = self.0.take() {
            file.abandon();
        }
    }
}

/// Most blocking Transfer jobs at once across the Runtime.
///
/// A job keeps its permit even when its stream is cancelled, reset, or timed out, so stalled
/// filesystem work cannot pile up beyond the Transfer stream limit.
const MAX_BLOCKING_JOBS: usize = 16;
static BLOCKING_JOBS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_BLOCKING_JOBS);

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ServiceError> + Send + 'static,
) -> Result<T, ServiceError> {
    let Ok(permit) = BLOCKING_JOBS.acquire().await else {
        return Err(ServiceError::Internal);
    };
    tokio::task::spawn_blocking(move || {
        let _held = permit;
        work()
    })
    .await
    .unwrap_or(Err(ServiceError::Internal))
}

async fn timed_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ServiceError> + Send + 'static,
) -> Result<T, ServiceError> {
    tokio::time::timeout(reply::STALL_DEADLINE, blocking(work))
        .await
        .map_err(|_| ServiceError::TimedOut)?
}

/// Durable record of upload staging files, written before a staging file exists.
///
/// A Runtime restart removes every recorded file, so no staging file outlives its operation.
pub trait StagingJournal: Send + Sync {
    /// Durably records one staging path before it is created.
    fn record(&self, path: &str) -> impl Future<Output = Result<(), ServiceError>> + Send;

    /// Forgets one staging path after its file was finalized or removed.
    fn forget(&self, path: &str) -> impl Future<Output = ()> + Send;
}

impl<T: StagingJournal + ?Sized> StagingJournal for std::sync::Arc<T> {
    fn record(&self, path: &str) -> impl Future<Output = Result<(), ServiceError>> + Send {
        (**self).record(path)
    }

    fn forget(&self, path: &str) -> impl Future<Output = ()> + Send {
        (**self).forget(path)
    }
}

/// One Get of a content-addressed file: its path, resume offset and expected identity.
pub type BlobGet = (RemotePath, u64, Option<ContentIdentity>);

/// Serves a Get of one content-addressed file, which must be exactly `content`.
///
/// `content` is its size and BLAKE3 hash. A file that differs fails with `integrity_mismatch`
/// instead of being passed on as if it were the content recorded.
pub async fn serve_blob<R, W>(
    root: PathBuf,
    ((path, offset, expected), content): (BlobGet, (u64, [u8; 32])),
    (reader, writer): (&mut FrameReader<R>, &mut FrameWriter<W>),
) -> OperationReport
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    Box::pin(download::serve(
        root,
        (path, offset, expected, Some(content)),
        (reader, writer),
    ))
    .await
}

/// Serves one Transfer request inside the canonical local directory of its exported root.
///
/// `stop` is cancelled on Runtime shutdown or withdrawn authorization so an accepted upload runs
/// bounded discard rather than dropping its staging file synchronously on a Tokio worker.
pub async fn serve_transfer<R, W, J>(
    (root, request_id): (PathBuf, RequestId),
    (request, journal, stop): (TransferRequest, &J, &CancellationToken),
    (reader, writer): (&mut FrameReader<R>, &mut FrameWriter<W>),
) -> OperationReport
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    J: StagingJournal + Clone + 'static,
{
    match request {
        TransferRequest::Get(TransferResource::File(path), offset, expected) => {
            tokio::select! {
                biased;
                () = stop.cancelled() => reply::lost(ServiceError::Unavailable, (0, 0)),
                report = Box::pin(download::serve(
                    root,
                    (path, offset, expected, None),
                    (reader, writer),
                )) => report,
            }
        }
        TransferRequest::Put(TransferResource::File(path), size, mode) => {
            let target = upload::Target {
                root,
                path,
                size,
                mode,
                request_id,
            };
            Box::pin(upload::serve(target, (journal, stop), (reader, writer))).await
        }
    }
}

#[cfg(test)]
mod hooks {
    use std::{
        collections::HashMap,
        path::{Path, PathBuf},
        sync::{Mutex, OnceLock},
    };

    #[derive(Clone, Copy, Eq, Hash, PartialEq)]
    pub(super) enum Stage {
        Open,
        Read,
        Create,
        Write,
        Finalize,
        Discard,
    }

    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: OnceLock<Mutex<HashMap<(Stage, PathBuf), Hook>>> = OnceLock::new();

    fn map() -> &'static Mutex<HashMap<(Stage, PathBuf), Hook>> {
        HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(super) fn install(stage: Stage, root: PathBuf, hook: Hook) {
        map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((stage, root), hook);
    }

    pub(super) fn run(stage: Stage, root: &Path) {
        let hook = map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(stage, root.to_path_buf()));
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod upload_cancel_tests;
#[cfg(test)]
mod upload_deadline_tests;
#[cfg(test)]
mod upload_stop_tests;
#[cfg(test)]
mod upload_tests;
