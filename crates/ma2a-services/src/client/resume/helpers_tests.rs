use std::{
    ffi::OsStr,
    fs::Permissions,
    io,
    os::unix::fs::PermissionsExt as _,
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
            std::env::temp_dir().join(format!("ma2a-tidy-{label}-{}-{id}", std::process::id()));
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
fn symlink_private_directory_is_refused_as_foreign_directory() -> TestResult {
    let dir = TempDir::new("symlink-private")?;
    let target = dir.path().join("elsewhere");
    std::fs::create_dir(&target)?;
    std::os::unix::fs::symlink(&target, dir.path().join(PRIVATE_DIRECTORY))?;

    let err = Helpers::open(dir.path(), OsStr::new("report"))
        .err()
        .ok_or_else(|| io::Error::other("symlink private directory must be refused"))?;
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    Ok(())
}

#[test]
fn failed_open_after_creating_private_directory_tidies_it() -> TestResult {
    let dir = TempDir::new("failed-open-tidy")?;
    let too_long = "a".repeat(1024);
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

#[test]
fn failed_open_keeps_existing_unmarked_private_directory_and_active_locks() -> TestResult {
    let operator = TempDir::new("failed-open-operator")?;
    let private = operator.path().join(PRIVATE_DIRECTORY);
    std::fs::create_dir(&private)?;
    std::fs::set_permissions(&private, Permissions::from_mode(0o700))?;
    let too_long = "a".repeat(1024);
    assert!(Helpers::open(operator.path(), OsStr::new(&too_long)).is_err());
    assert!(private.exists());
    assert!(!private.join(LOCKS).exists());

    let active = TempDir::new("failed-open-active")?;
    let (helpers, lease) = Helpers::open(active.path(), OsStr::new("report"))?;
    assert!(Helpers::open(active.path(), OsStr::new(&too_long)).is_err());
    assert!(active.path().join(PRIVATE_DIRECTORY).join(CREATED).exists());
    assert!(active.path().join(PRIVATE_DIRECTORY).join(LOCKS).exists());
    lease.release(&helpers.locks);
    helpers.tidy();
    assert!(!active.path().join(PRIVATE_DIRECTORY).exists());
    Ok(())
}
