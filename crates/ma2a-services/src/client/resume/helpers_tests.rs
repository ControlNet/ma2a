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
fn replaced_non_private_directory_is_not_marked_by_tidy() -> TestResult {
    let dir = TempDir::new("replaced-non-private")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(None))?;
    lease.release(&helpers.locks);
    let private = dir.path().join(PRIVATE_DIRECTORY);

    helpers.tidy_with(|| {
        let _removed = std::fs::remove_dir(&private);
        let _created = std::fs::create_dir(&private);
        let _perms = std::fs::set_permissions(&private, Permissions::from_mode(0o755));
        let _written = std::fs::write(private.join("sentinel"), b"keep");
    });

    assert!(
        !private.join(CREATED).exists(),
        "tidy must not write created marker into a replaced non-private directory"
    );
    assert_eq!(std::fs::read(private.join("sentinel"))?, b"keep");
    Ok(())
}

#[test]
fn replaced_private_directory_is_not_marked_by_tidy() -> TestResult {
    let dir = TempDir::new("replaced-private")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(None))?;
    lease.release(&helpers.locks);
    let private = dir.path().join(PRIVATE_DIRECTORY);

    helpers.tidy_with(|| {
        let _removed = std::fs::remove_dir(&private);
        let _created = std::fs::create_dir(&private);
        let _perms = std::fs::set_permissions(&private, Permissions::from_mode(0o700));
        let _written = std::fs::write(private.join("sentinel"), b"keep");
    });

    assert!(
        !private.join(CREATED).exists(),
        "tidy must not write created marker into a different directory"
    );
    assert_eq!(std::fs::read(private.join("sentinel"))?, b"keep");
    Ok(())
}

#[test]
fn directory_made_non_private_before_remove_is_not_marked_by_tidy() -> TestResult {
    let dir = TempDir::new("made-non-private")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(None))?;
    lease.release(&helpers.locks);
    let private = dir.path().join(PRIVATE_DIRECTORY);

    helpers.tidy_with(|| {
        let _perms = std::fs::set_permissions(&private, Permissions::from_mode(0o755));
        let _written = std::fs::write(private.join("sentinel"), b"keep");
    });

    assert!(
        !private.join(CREATED).exists(),
        "tidy must not write created marker into a directory that is no longer private"
    );
    Ok(())
}

#[test]
fn same_private_directory_with_remaining_file_keeps_marker() -> TestResult {
    let dir = TempDir::new("same-private")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(None))?;
    lease.release(&helpers.locks);
    let private = dir.path().join(PRIVATE_DIRECTORY);

    helpers.tidy_with(|| {
        let _written = std::fs::write(private.join("sentinel"), b"keep");
    });

    assert_eq!(std::fs::read(private.join(CREATED))?, CREATED_CONTENT);
    Ok(())
}

#[test]
fn empty_replaced_directory_is_not_removed_by_tidy() -> TestResult {
    for (label, mode) in [("private", 0o700), ("non-private", 0o755)] {
        let dir = TempDir::new(&format!("empty-replaced-{label}"))?;
        let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(None))?;
        lease.release(&helpers.locks);
        let private = dir.path().join(PRIVATE_DIRECTORY);

        helpers.tidy_with(|| {
            let _removed = std::fs::remove_dir(&private);
            let _created = std::fs::create_dir(&private);
            let _perms = std::fs::set_permissions(&private, Permissions::from_mode(mode));
        });

        assert!(
            private.exists(),
            "tidy must not remove an empty {label} replacement directory"
        );
        assert!(
            !private.join(CREATED).exists(),
            "tidy must not mark an empty {label} replacement directory"
        );
    }
    Ok(())
}

#[test]
fn symlink_private_directory_is_refused_as_foreign_directory() -> TestResult {
    let dir = TempDir::new("symlink-private")?;
    let target = dir.path().join("elsewhere");
    std::fs::create_dir(&target)?;
    std::os::unix::fs::symlink(&target, dir.path().join(PRIVATE_DIRECTORY))?;

    let err = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(None))
        .err()
        .ok_or_else(|| io::Error::other("symlink private directory must be refused"))?;
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    Ok(())
}

#[test]
fn failed_open_after_creating_private_directory_tidies_it() -> TestResult {
    let dir = TempDir::new("failed-open-tidy")?;
    let too_long = "a".repeat(1024);
    let err = Helpers::open(dir.path(), OsStr::new(&too_long), &|| Ok(None))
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
    assert!(Helpers::open(operator.path(), OsStr::new(&too_long), &|| Ok(None)).is_err());
    assert!(private.exists());
    assert!(!private.join(LOCKS).exists());

    let active = TempDir::new("failed-open-active")?;
    let (helpers, lease) = Helpers::open(active.path(), OsStr::new("report"), &|| Ok(None))?;
    assert!(Helpers::open(active.path(), OsStr::new(&too_long), &|| Ok(None)).is_err());
    assert!(active.path().join(PRIVATE_DIRECTORY).join(CREATED).exists());
    assert!(active.path().join(PRIVATE_DIRECTORY).join(LOCKS).exists());
    lease.release(&helpers.locks);
    helpers.tidy();
    assert!(!active.path().join(PRIVATE_DIRECTORY).exists());
    Ok(())
}
