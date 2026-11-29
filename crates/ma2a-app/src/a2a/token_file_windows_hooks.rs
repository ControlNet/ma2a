//! Deterministic test hooks for Windows A2A token-file publication and lock-setup races.

use std::{
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HookPoint {
    PublishValidated,
    TargetMoved,
    LocksCreated,
    LocksPinNotFound,
    InitLockExists,
}

type HookEntry = (HookPoint, PathBuf, Box<dyn FnOnce() + Send>);

static HOOKS: LazyLock<Mutex<Vec<HookEntry>>> = LazyLock::new(|| Mutex::new(Vec::new()));

pub(crate) struct HookGuard {
    point: HookPoint,
    path: PathBuf,
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        let mut hooks = HOOKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        hooks.retain(|(point, path, _)| *point != self.point || *path != self.path);
    }
}

pub(crate) fn install(
    point: HookPoint,
    path: &Path,
    hook: impl FnOnce() + Send + 'static,
) -> HookGuard {
    let path = path.to_path_buf();
    HOOKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((point, path.clone(), Box::new(hook)));
    HookGuard { point, path }
}

pub(crate) fn run(point: HookPoint, path: &Path) {
    let hook = {
        let mut hooks = HOOKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        hooks
            .iter()
            .position(|(entry_point, entry_path, _)| *entry_point == point && entry_path == path)
            .map(|index| hooks.remove(index).2)
    };
    if let Some(hook) = hook {
        hook();
    }
}
