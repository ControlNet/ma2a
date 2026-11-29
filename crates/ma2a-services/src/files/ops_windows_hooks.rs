//! Deterministic test hooks for Windows Files operation race tests.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(super) enum Stage {
    Mkdir,
    Rename,
    Remove,
}

type Hook = Box<dyn FnOnce() + Send>;
static HOOKS: OnceLock<Mutex<HashMap<(Stage, PathBuf), Hook>>> = OnceLock::new();

fn map() -> &'static Mutex<HashMap<(Stage, PathBuf), Hook>> {
    HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) struct Guard(Stage, PathBuf);

impl Drop for Guard {
    fn drop(&mut self) {
        map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(self.0, self.1.clone()));
    }
}

pub(super) fn install(
    stage: Stage,
    directory: &Path,
    hook: impl FnOnce() + Send + 'static,
) -> Guard {
    map()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((stage, directory.to_path_buf()), Box::new(hook));
    Guard(stage, directory.to_path_buf())
}

pub(super) fn run(stage: Stage, directory: &Path) {
    let hook = map()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&(stage, directory.to_path_buf()));
    if let Some(hook) = hook {
        hook();
    }
}
