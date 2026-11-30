//! Deterministic test hooks for fault injection in Windows replacement.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

type Hook = Box<dyn FnOnce() + Send>;
static AFTER_VALIDATION: OnceLock<Mutex<HashMap<PathBuf, Hook>>> = OnceLock::new();
static AFTER_TARGET_MOVED: OnceLock<Mutex<HashMap<PathBuf, Hook>>> = OnceLock::new();

fn map(
    slot: &'static OnceLock<Mutex<HashMap<PathBuf, Hook>>>,
) -> &'static Mutex<HashMap<PathBuf, Hook>> {
    slot.get_or_init(|| Mutex::new(HashMap::new()))
}

fn run(slot: &'static OnceLock<Mutex<HashMap<PathBuf, Hook>>>, directory: &Path) {
    let hook = map(slot)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(directory);
    if let Some(hook) = hook {
        hook();
    }
}

pub(in crate::files) fn run_after_validation(directory: &Path) {
    run(&AFTER_VALIDATION, directory);
}

pub(in crate::files) fn run_after_target_moved(directory: &Path) {
    run(&AFTER_TARGET_MOVED, directory);
}
