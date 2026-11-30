use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> io::Result<Self> {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ma2a-tidy-win-{label}-{}-{id}", std::process::id()));
        let _removed = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn empty_marked_directory_is_removed_by_tidy() -> TestResult {
    let dir = TempDir::new("empty-marked")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"))?;
    lease.release(&helpers.locks);
    let private = dir.path().join(PRIVATE_DIRECTORY);

    helpers.tidy();

    assert!(!private.exists());
    Ok(())
}

#[test]
fn failed_open_after_creating_private_directory_tidies_it() -> TestResult {
    let dir = TempDir::new("failed-open-tidy")?;
    let too_long = "a".repeat(300);
    let err = Helpers::open(dir.path(), OsStr::new(&too_long))
        .err()
        .ok_or_else(|| io::Error::other("overlong lock name must fail"))?;
    assert_ne!(err.kind(), io::ErrorKind::WouldBlock);
    assert!(
        !dir.path().join(PRIVATE_DIRECTORY).exists(),
        "newly created .ma2a-downloads must be tidied when open fails"
    );
    Ok(())
}
