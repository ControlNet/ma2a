//! Staging-journal ownership and bounded blocking helpers for uploads.

#[cfg(test)]
use std::path::PathBuf;

use ma2a_core::service::{ServiceError, WriteMode};
use tokio::{
    io::AsyncRead,
    sync::{SemaphorePermit, oneshot},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use super::{BLOCKING_JOBS, StagedFile, StagingJournal, blocking};
use crate::{
    FrameReader,
    files::TempFile,
    reply::{self, STALL_DEADLINE},
};

/// Owns the obligation to forget one recorded staging path once deletion or publish is confirmed.
pub(super) struct StagingLease<J: StagingJournal + Clone + 'static> {
    journal: J,
    path: String,
    active: bool,
    #[cfg(test)]
    pub(super) hook_root: PathBuf,
}

impl<J: StagingJournal + Clone + 'static> StagingLease<J> {
    pub(super) const fn new(journal: J, path: String, #[cfg(test)] hook_root: PathBuf) -> Self {
        Self {
            journal,
            path,
            active: true,
            #[cfg(test)]
            hook_root,
        }
    }

    pub(super) async fn forget(&mut self) {
        if self.active {
            self.active = false;
            self.journal.forget(&self.path).await;
        }
    }

    pub(super) const fn disarm(&mut self) {
        self.active = false;
    }

    /// Transfers record removal to a watcher that forgets only after confirmed cleanup.
    fn forget_when_confirmed(&mut self, confirmed: oneshot::Receiver<bool>) {
        if !self.active {
            return;
        }
        self.active = false;
        let journal = self.journal.clone();
        let path = self.path.clone();
        tokio::spawn(async move {
            if matches!(confirmed.await, Ok(true)) {
                journal.forget(&path).await;
            }
        });
    }
}

/// Acquires one blocking-job permit before `deadline`.
pub(super) async fn acquire_permit(
    deadline: Instant,
) -> Result<SemaphorePermit<'static>, ServiceError> {
    tokio::time::timeout_at(deadline, BLOCKING_JOBS.acquire())
        .await
        .map_err(|_| ServiceError::TimedOut)?
        .map_err(|_| ServiceError::Internal)
}

/// Creates a staging file under `BLOCKING_JOBS`, keeping `lease` until cleanup is confirmed.
pub(super) async fn create<R, J>(
    lease: &mut StagingLease<J>,
    (reader, stop): (&mut FrameReader<R>, &CancellationToken),
    work: impl FnOnce() -> Result<TempFile, ServiceError> + Send + 'static,
) -> Result<StagedFile, ServiceError>
where
    R: AsyncRead + Unpin,
    J: StagingJournal + Clone + 'static,
{
    #[cfg(test)]
    let hook_root = lease.hook_root.clone();
    let deadline = Instant::now() + STALL_DEADLINE;
    match tokio::select! {
        biased;
        () = stop.cancelled() => Err(ServiceError::Unavailable),
        permit = acquire_permit(deadline) => permit,
        error = reply::client_cancelled(reader) => Err(error),
    } {
        Ok(permit) => {
            run_staged_with((lease, permit, deadline), (Some(reader), stop), move || {
                #[cfg(test)]
                super::hooks::run(super::hooks::Stage::Create, &hook_root);
                work().map_err(|error| (error, true))
            })
            .await
        }
        Err(error) => {
            lease.forget().await;
            Err(error)
        }
    }
}

/// Runs a blocking staging operation under `permit`, keeping `lease` until cleanup is confirmed.
pub(super) async fn run_staged<J, F>(
    (lease, permit, deadline): (&mut StagingLease<J>, SemaphorePermit<'static>, Instant),
    stop: &CancellationToken,
    work: F,
) -> Result<StagedFile, ServiceError>
where
    J: StagingJournal + Clone + 'static,
    F: FnOnce() -> Result<TempFile, (ServiceError, bool)> + Send + 'static,
{
    run_staged_with(
        (lease, permit, deadline),
        (None::<&mut FrameReader<tokio::io::Empty>>, stop),
        work,
    )
    .await
}

async fn run_staged_with<R, J, F>(
    (lease, permit, deadline): (&mut StagingLease<J>, SemaphorePermit<'static>, Instant),
    (reader, stop): (Option<&mut FrameReader<R>>, &CancellationToken),
    work: F,
) -> Result<StagedFile, ServiceError>
where
    R: AsyncRead + Unpin,
    J: StagingJournal + Clone + 'static,
    F: FnOnce() -> Result<TempFile, (ServiceError, bool)> + Send + 'static,
{
    let (tx, mut rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _held = permit;
        match work() {
            Ok(temporary) => {
                if let Err(Ok(staged)) = tx.send(Ok(StagedFile::new(temporary))) {
                    let removed = staged.into_inner().is_some_and(TempFile::remove);
                    let _sent = done_tx.send(removed);
                }
            }
            Err((error, removed)) => {
                if tx.send(Err((error, removed))).is_err() {
                    let _sent = done_tx.send(removed);
                }
            }
        }
    });
    let outcome = tokio::select! {
        biased;
        () = stop.cancelled() => Err(ServiceError::Unavailable),
        outcome = tokio::time::timeout_at(deadline, &mut rx) => {
            outcome.map_err(|_| ServiceError::TimedOut)
        }
        error = async {
            match reader {
                Some(reader) => reply::client_cancelled(reader).await,
                None => std::future::pending().await,
            }
        } => Err(error),
    };
    match outcome {
        Ok(Ok(Ok(temporary))) => Ok(temporary),
        Ok(Ok(Err((error, removed)))) => {
            if removed {
                lease.forget().await;
            } else {
                lease.disarm();
            }
            Err(error)
        }
        Ok(Err(_)) => {
            lease.disarm();
            Err(ServiceError::Internal)
        }
        Err(error) => {
            rx.close();
            match rx.try_recv() {
                Ok(Ok(temporary)) => discard(Some(temporary), lease).await,
                Ok(Err((_err, removed))) => {
                    if removed {
                        lease.forget().await;
                    } else {
                        lease.disarm();
                    }
                }
                Err(_) => lease.forget_when_confirmed(done_rx),
            }
            Err(error)
        }
    }
}

/// Finalizes a committed upload on a blocking thread and forgets the journal once absent.
pub(super) async fn finalize<J: StagingJournal + Clone + 'static>(
    temporary: TempFile,
    (destination, mode): (String, WriteMode),
    lease: &mut StagingLease<J>,
) -> Result<(), ServiceError> {
    let staging_path = lease.path.clone();
    #[cfg(test)]
    let hook_root = lease.hook_root.clone();
    let outcome = blocking(move || {
        #[cfg(test)]
        super::hooks::run(super::hooks::Stage::Finalize, &hook_root);
        let result = temporary.finalize(&destination, mode);
        let gone = result.is_ok()
            || matches!(
                std::fs::symlink_metadata(&staging_path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            );
        Ok((result, gone))
    })
    .await;
    match outcome {
        Ok((result, gone)) => {
            if gone {
                lease.forget().await;
            } else {
                lease.disarm();
            }
            result
        }
        Err(error) => {
            lease.disarm();
            Err(error)
        }
    }
}

/// Removes an unpublished staging file under `BLOCKING_JOBS`, keeping the journal if cleanup fails.
pub(super) async fn discard<J: StagingJournal + Clone + 'static>(
    temporary: Option<StagedFile>,
    lease: &mut StagingLease<J>,
) {
    let Some(temporary) = temporary else {
        return;
    };
    let deadline = Instant::now() + STALL_DEADLINE;
    let Ok(permit) = acquire_permit(deadline).await else {
        drop(temporary);
        lease.disarm();
        return;
    };
    let (done_tx, mut done_rx) = oneshot::channel();
    #[cfg(test)]
    let hook_root = lease.hook_root.clone();
    tokio::task::spawn_blocking(move || {
        let _held = permit;
        #[cfg(test)]
        super::hooks::run(super::hooks::Stage::Discard, &hook_root);
        let removed = temporary.into_inner().is_some_and(TempFile::remove);
        let _sent = done_tx.send(removed);
    });
    match tokio::time::timeout_at(deadline, &mut done_rx).await {
        Ok(Ok(true)) => lease.forget().await,
        Ok(Ok(false) | Err(_)) => lease.disarm(),
        Err(_) => lease.forget_when_confirmed(done_rx),
    }
}
