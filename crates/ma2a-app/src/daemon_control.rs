//! Deciding what to do about a state directory's daemon, and proving it happened.

use std::{fs::File, io, path::Path, time::Duration};

use ma2a_runtime::ipc::{DaemonReport, IpcError, IpcPaths, LocalApiClient};

use crate::AppError;

#[cfg(debug_assertions)]
mod hold;
mod legacy;
mod spawn;
mod state;
mod teardown;

pub(crate) use spawn::LAUNCH_NONCE_VARIABLE;
use spawn::spawn_daemon;
pub(crate) use state::{DaemonState, classify, endpoint_answers};
pub(crate) use teardown::wait_until_released;

/// Last-resort bound on a daemon that neither reports readiness nor exits.
///
/// Startup does not wait on this: the daemon reports readiness on a pipe, so the
/// common case returns as soon as it is genuinely ready and a daemon that dies is
/// noticed at once through end-of-file. This only stops a caller hanging forever
/// on a child that does neither, so it is deliberately generous; a tight value
/// here failed cold starts that were still legitimately progressing.
const STARTUP_DEADLINE: Duration = Duration::from_secs(60);

const MAX_RETRY_MILLIS: u64 = 100;

#[derive(Clone, Copy, Debug)]
pub(crate) enum StartOutcome {
    Started,
    AlreadyRunning,
}

/// Requires a daemon that can serve business commands.
///
/// This path never creates directories, takes the startup lock, or launches
/// anything. An owner that has stopped answering is reported as exactly that,
/// because telling a caller "not running" would invite it to start a second one.
pub(crate) async fn require(paths: &IpcPaths) -> Result<(), AppError> {
    match classify(paths).await? {
        // Both of these speak this version's business API; only one of them also
        // speaks the lifecycle plane, which business commands do not need.
        DaemonState::Ready(_) | DaemonState::LegacyCurrentApi => Ok(()),
        DaemonState::Absent => Err(AppError::DaemonStopped),
        DaemonState::IncompatibleLifecycle(_) | DaemonState::LegacyIncompatible => {
            Err(IpcError::VersionMismatch.into())
        }
        refusal => Err(refusal.into_refusal()),
    }
}

/// Starts the daemon for this state directory, or reports why it will not.
pub(crate) async fn start(state_dir: &Path, paths: &IpcPaths) -> Result<StartOutcome, AppError> {
    paths.prepare()?;
    let startup_lock = open_lock(&paths.startup_lock_path())?;
    acquire_startup_lock(&startup_lock).await?;
    start_locked(state_dir, paths).await
}

/// Stops the daemon and returns only once it has released the state directory.
pub(crate) async fn stop(paths: &IpcPaths) -> Result<(), AppError> {
    // A never-used directory needs no runtime files. Classifying an owner must
    // happen under startup.lock, where a new generation cannot overtake it.
    if !paths.runtime_dir().exists() {
        return Err(AppError::DaemonStopped);
    }
    paths.prepare()?;
    let startup_lock = open_lock(&paths.startup_lock_path())?;
    acquire_startup_lock(&startup_lock).await?;
    stop_locked(paths).await
}

/// Stops to proven absence and then starts. It never does only the second half.
pub(crate) async fn restart(state_dir: &Path, paths: &IpcPaths) -> Result<(), AppError> {
    paths.prepare()?;
    let startup_lock = open_lock(&paths.startup_lock_path())?;
    acquire_startup_lock(&startup_lock).await?;
    match classify(paths).await? {
        DaemonState::Absent => {}
        DaemonState::Ready(_)
        | DaemonState::IncompatibleLifecycle(_)
        | DaemonState::LegacyCurrentApi
        | DaemonState::LegacyIncompatible => {
            stop_locked(paths).await?;
            // Starting is only allowed once the previous owner is proven gone,
            // and the only thing that proves that is looking again.
            match classify(paths).await? {
                DaemonState::Absent => {}
                remaining => return Err(remaining.into_refusal()),
            }
        }
        refusal => return Err(refusal.into_refusal()),
    }
    start_locked(state_dir, paths).await?;
    Ok(())
}

async fn start_locked(state_dir: &Path, paths: &IpcPaths) -> Result<StartOutcome, AppError> {
    match classify(paths).await? {
        DaemonState::Ready(_) | DaemonState::LegacyCurrentApi => {
            return Ok(StartOutcome::AlreadyRunning);
        }
        DaemonState::Absent => {}
        DaemonState::IncompatibleLifecycle(report) => {
            legacy::announce_replacement();
            stop_through_lifecycle(paths, &report).await?;
        }
        DaemonState::LegacyIncompatible => legacy::stop_incompatible(paths).await?,
        refusal => return Err(refusal.into_refusal()),
    }
    // Only a daemon that actually claims the singleton lock may reclaim a stale
    // endpoint. The launcher never unlinks one based on a classification.
    #[cfg(debug_assertions)]
    hold::before_spawn().await;
    let _launched = spawn_daemon(state_dir, paths).await?;
    Ok(StartOutcome::Started)
}

async fn stop_locked(paths: &IpcPaths) -> Result<(), AppError> {
    let state = classify(paths).await?;
    #[cfg(debug_assertions)]
    hold::before_stop().await;
    match state {
        DaemonState::Absent => Err(AppError::DaemonStopped),
        DaemonState::Ready(report) => stop_through_lifecycle(paths, &report).await,
        DaemonState::IncompatibleLifecycle(report) => {
            legacy::announce_replacement();
            stop_through_lifecycle(paths, &report).await
        }
        // A daemon that predates the lifecycle plane can only be asked through
        // the command it does understand, on the plane its Runtime serves.
        DaemonState::LegacyCurrentApi => legacy::stop_current_api(paths).await,
        DaemonState::LegacyIncompatible => legacy::stop_incompatible(paths).await,
        refusal => Err(refusal.into_refusal()),
    }
}

/// Stops a daemon through the fixed lifecycle plane and proves it went away.
///
/// The request is bounded by the lifecycle deadline and touches nothing the
/// daemon's Runtime owns, so a Runtime that will never answer cannot prevent it.
async fn stop_through_lifecycle(
    paths: &IpcPaths,
    departing: &DaemonReport,
) -> Result<(), AppError> {
    LocalApiClient::new(paths.clone()).request_stop().await?;
    wait_until_released(paths, Some(departing)).await
}

pub(crate) async fn acquire_startup_lock(lock: &File) -> Result<(), AppError> {
    tokio::time::timeout(STARTUP_DEADLINE, async {
        let mut attempt = 0;
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok::<(), AppError>(()),
                Err(std::fs::TryLockError::WouldBlock) => {
                    #[cfg(debug_assertions)]
                    hold::startup_lock_contended();
                    tokio::time::sleep(retry_delay(attempt)).await;
                    attempt = attempt.saturating_add(1);
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "daemon startup lock timed out"))??;
    Ok(())
}

#[cfg(windows)]
fn open_runtime_file(path: &Path, options: &mut std::fs::OpenOptions) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    let file = options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok(file)
}

pub(crate) fn open_lock(path: &Path) -> Result<File, AppError> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags};
        let fd = rustix::fs::open(
            path,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io::Error::from)?;
        Ok(File::from(fd))
    }
    #[cfg(windows)]
    {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        Ok(open_runtime_file(path, &mut options)?)
    }
}

pub(crate) fn open_runtime_write(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags};
        let fd = rustix::fs::open(
            path,
            OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io::Error::from)?;
        Ok(File::from(fd))
    }
    #[cfg(windows)]
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(false);
        let file = open_runtime_file(path, &mut options)?;
        file.set_len(0)?;
        Ok(file)
    }
}

pub(crate) fn open_runtime_read(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags};
        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        Ok(File::from(fd))
    }
    #[cfg(windows)]
    {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        open_runtime_file(path, &mut options)
    }
}

const fn retry_delay(attempt: u32) -> Duration {
    let shift = if attempt > 4 { 4 } else { attempt };
    let millis = 5_u64 << shift;
    Duration::from_millis(if millis > MAX_RETRY_MILLIS {
        MAX_RETRY_MILLIS
    } else {
        millis
    })
}

#[cfg(test)]
#[path = "daemon_control_tests.rs"]
mod tests;
