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
fn empty_replaced_directory_is_not_removed_by_tidy() -> TestResult {
    for (label, private_acl) in [("protected", true), ("inherited", false)] {
        let dir = TempDir::new(&format!("empty-replaced-{label}"))?;
        let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(()))?;
        lease.release(&helpers.locks);
        let private = dir.path().join(PRIVATE_DIRECTORY);

        helpers.tidy_with(|| {
            let _removed = std::fs::remove_dir(&private);
            let _created = if private_acl {
                crate::windows_files::create_protected_dir(&private)
            } else {
                std::fs::create_dir(&private)
            };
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
fn same_private_directory_with_remaining_file_keeps_marker() -> TestResult {
    let dir = TempDir::new("same-private")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(()))?;
    lease.release(&helpers.locks);
    let private = dir.path().join(PRIVATE_DIRECTORY);

    helpers.tidy_with(|| {
        let _written = std::fs::write(private.join("sentinel"), b"keep");
    });

    assert_eq!(std::fs::read(private.join(CREATED))?, CREATED_CONTENT);
    Ok(())
}

#[test]
fn empty_verified_directory_is_removed_by_tidy() -> TestResult {
    let dir = TempDir::new("empty-verified")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(()))?;
    lease.release(&helpers.locks);
    let private = dir.path().join(PRIVATE_DIRECTORY);

    helpers.tidy();

    assert!(!private.exists());
    Ok(())
}

#[test]
fn verified_delete_handle_prevents_replacement_between_check_and_delete() -> TestResult {
    let dir = TempDir::new("verified-delete-handle")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(()))?;
    lease.release(&helpers.locks);
    let private = dir.path().join(PRIVATE_DIRECTORY);
    let moved = dir.path().join("moved");

    helpers.tidy_after_verify(|| {
        assert!(
            std::fs::remove_dir(&private).is_err(),
            "held DELETE handle must block removing .ma2a-downloads after verification"
        );
        assert!(
            std::fs::rename(&private, &moved).is_err(),
            "held DELETE handle must block renaming .ma2a-downloads after verification"
        );
        assert!(private.exists());
    });

    assert!(!private.exists());
    assert!(!moved.exists());
    Ok(())
}
