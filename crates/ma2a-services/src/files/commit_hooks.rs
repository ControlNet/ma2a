//! Deterministic test hooks for fault injection in `commit` and Windows replacement.

#[cfg(windows)]
use std::collections::HashMap;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

static FAIL_UNLINK: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
#[cfg(windows)]
type Hook = Box<dyn FnOnce() + Send>;
#[cfg(windows)]
static AFTER_VALIDATION: OnceLock<Mutex<HashMap<PathBuf, Hook>>> = OnceLock::new();
#[cfg(windows)]
static AFTER_TARGET_MOVED: OnceLock<Mutex<HashMap<PathBuf, Hook>>> = OnceLock::new();

fn fail_unlink_set() -> &'static Mutex<HashSet<PathBuf>> {
    FAIL_UNLINK.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Causes the next post-hard-link staging unlink in `directory` to fail with permission denied.
pub(crate) struct FailUnlinkGuard(PathBuf);

impl Drop for FailUnlinkGuard {
    fn drop(&mut self) {
        fail_unlink_set()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

pub(crate) fn fail_next_staging_unlink(directory: &Path) -> FailUnlinkGuard {
    fail_unlink_set()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(directory.to_path_buf());
    FailUnlinkGuard(directory.to_path_buf())
}

pub(super) fn take_fail_unlink(directory: &Path) -> bool {
    fail_unlink_set()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(directory)
}

#[cfg(windows)]
fn map(
    slot: &'static OnceLock<Mutex<HashMap<PathBuf, Hook>>>,
) -> &'static Mutex<HashMap<PathBuf, Hook>> {
    slot.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(windows)]
pub(in crate::files) struct HookGuard {
    slot: &'static OnceLock<Mutex<HashMap<PathBuf, Hook>>>,
    directory: PathBuf,
}

#[cfg(windows)]
impl Drop for HookGuard {
    fn drop(&mut self) {
        map(self.slot)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.directory);
    }
}

#[cfg(windows)]
fn install(
    slot: &'static OnceLock<Mutex<HashMap<PathBuf, Hook>>>,
    directory: &Path,
    hook: impl FnOnce() + Send + 'static,
) -> HookGuard {
    map(slot)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(directory.to_path_buf(), Box::new(hook));
    HookGuard {
        slot,
        directory: directory.to_path_buf(),
    }
}

#[cfg(windows)]
fn run(slot: &'static OnceLock<Mutex<HashMap<PathBuf, Hook>>>, directory: &Path) {
    let hook = map(slot)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(directory);
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(windows)]
pub(in crate::files) fn on_after_validation(
    directory: &Path,
    hook: impl FnOnce() + Send + 'static,
) -> HookGuard {
    install(&AFTER_VALIDATION, directory, hook)
}

#[cfg(windows)]
pub(in crate::files) fn run_after_validation(directory: &Path) {
    run(&AFTER_VALIDATION, directory);
}

#[cfg(windows)]
pub(in crate::files) fn on_after_target_moved(
    directory: &Path,
    hook: impl FnOnce() + Send + 'static,
) -> HookGuard {
    install(&AFTER_TARGET_MOVED, directory, hook)
}

#[cfg(windows)]
pub(in crate::files) fn run_after_target_moved(directory: &Path) {
    run(&AFTER_TARGET_MOVED, directory);
}
