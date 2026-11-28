use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use super::Repository;
use crate::{StoreConfig, StoreError, permissions};

static NEXT_STATE: AtomicU64 = AtomicU64::new(0);

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, StoreError> {
        let serial = NEXT_STATE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ma2a-repo-{label}-{}-{serial}", std::process::id()));
        let _stale = fs::remove_dir_all(&path);
        permissions::ensure_private_dir(&path, "test state directory")?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _cleanup = fs::remove_dir_all(&self.path);
    }
}

#[cfg(unix)]
struct UmaskGuard(rustix::fs::Mode);

#[cfg(unix)]
impl UmaskGuard {
    fn set(mode: rustix::fs::Mode) -> Self {
        let previous = rustix::process::umask(mode);
        Self(previous)
    }
}

#[cfg(unix)]
impl Drop for UmaskGuard {
    fn drop(&mut self) {
        let _restored = rustix::process::umask(self.0);
    }
}

#[cfg(unix)]
static UMASK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(unix)]
#[test]
fn database_file_is_private_before_post_open_step_under_permissive_umask() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let _lock = UMASK_LOCK.lock().map_err(|_| "umask mutex poisoned")?;
    let _umask = UmaskGuard::set(rustix::fs::Mode::WGRP | rustix::fs::Mode::WOTH);
    let state = TempDir::new("unix-umask")?;
    let config = StoreConfig::new(&state.path);
    let mut mode_on_open = None;

    let result = Repository::open_with_after_open(&config, |database_path| {
        mode_on_open = Some(fs::symlink_metadata(database_path)?.permissions().mode() & 0o777);
        Err(StoreError::InvalidStateDirectory)
    });

    assert!(matches!(result, Err(StoreError::InvalidStateDirectory)));
    assert_eq!(mode_on_open, Some(0o600));
    Repository::open(&config)?;
    Ok(())
}

#[cfg(windows)]
#[test]
fn database_file_is_private_before_post_open_step_on_windows() -> TestResult {
    let state = TempDir::new("win-dacl")?;
    let config = StoreConfig::new(&state.path);

    let result = Repository::open_with_after_open(&config, |database_path| {
        permissions::validate_private_file(database_path, "SQLite database")?;
        Err(StoreError::InvalidStateDirectory)
    });

    assert!(
        matches!(result, Err(StoreError::InvalidStateDirectory)),
        "{result:?}"
    );
    Repository::open(&config)?;
    Ok(())
}

#[test]
fn precreated_empty_database_file_opens_and_migrates() -> TestResult {
    let state = TempDir::new("empty-precreate")?;
    let config = StoreConfig::new(&state.path);
    let file = permissions::create_new_private_file(&config.database_path(), "SQLite database")?;
    drop(file);

    let repository = Repository::open(&config)?;
    assert_eq!(repository.revision()?, 0);
    Ok(())
}
