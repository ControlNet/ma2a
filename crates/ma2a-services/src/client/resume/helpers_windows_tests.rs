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
        let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(None))?;
        lease.release(&helpers.locks);
        let private = dir.path().join(PRIVATE_DIRECTORY);

        helpers.tidy_with(|| {
            let _removed = std::fs::remove_dir_all(&private);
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
fn empty_verified_directory_is_removed_by_tidy() -> TestResult {
    let dir = TempDir::new("empty-verified")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(None))?;
    lease.release(&helpers.locks);
    let private = dir.path().join(PRIVATE_DIRECTORY);

    helpers.tidy();

    assert!(!private.exists());
    Ok(())
}

#[test]
fn verified_delete_handle_prevents_replacement_between_check_and_delete() -> TestResult {
    let dir = TempDir::new("verified-delete-handle")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(None))?;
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

#[test]
fn open_retries_while_tidy_holds_delete_handle() -> TestResult {
    use std::{
        sync::{atomic::AtomicUsize, mpsc},
        time::Duration,
    };

    let dir = TempDir::new("open-vs-delete-handle")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("first"), &|| Ok(None))?;
    lease.release(&helpers.locks);

    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let tidier = std::thread::spawn(move || {
        helpers.tidy_after_verify(move || {
            let _ = ready_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
        });
        let _ = done_tx.send(());
    });

    ready_rx.recv()?;
    let attempts = AtomicUsize::new(0);
    let opened = Helpers::open(dir.path(), OsStr::new("second"), &|| {
        if attempts.fetch_add(1, Ordering::SeqCst) == 1 {
            let _ = release_tx.send(());
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
        }
        Ok(None)
    });
    let _ = release_tx.send(());
    tidier
        .join()
        .map_err(|_| io::Error::other("tidier panicked"))?;

    let (second, second_lease) = opened?;
    second_lease.release(&second.locks);
    second.tidy();
    assert!(!dir.path().join(PRIVATE_DIRECTORY).exists());
    Ok(())
}

#[test]
fn open_retries_while_tidy_holds_delete_pending_handle() -> TestResult {
    use std::{
        fs::OpenOptions,
        os::windows::fs::OpenOptionsExt as _,
        sync::{atomic::AtomicUsize, mpsc},
        time::Duration,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let dir = TempDir::new("open-vs-delete-pending")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("first"), &|| Ok(None))?;
    lease.release(&helpers.locks);
    drop(helpers);
    let private = dir.path().join(PRIVATE_DIRECTORY);
    std::fs::remove_dir(private.join(LOCKS))?;
    std::fs::remove_file(private.join(CREATED))?;

    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let private_for_thread = private.clone();
    let deleter = std::thread::spawn(move || -> io::Result<()> {
        let handle = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&private_for_thread)?;
        crate::windows_files::mark_delete_on_close(&handle)?;
        let _ = ready_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(2));
        drop(handle);
        let _ = done_tx.send(());
        Ok(())
    });

    ready_rx.recv()?;
    let attempts = AtomicUsize::new(0);
    let opened = Helpers::open(dir.path(), OsStr::new("second"), &|| {
        if attempts.fetch_add(1, Ordering::SeqCst) == 1 {
            let _ = release_tx.send(());
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
        }
        Ok(None)
    });
    let _ = release_tx.send(());
    deleter
        .join()
        .map_err(|_| io::Error::other("deleter panicked"))??;

    let (second, second_lease) = opened?;
    second_lease.release(&second.locks);
    second.tidy();
    assert!(!private.exists());
    Ok(())
}

#[test]
fn concurrent_open_and_tidy_never_reports_foreign_directory() -> TestResult {
    let dir = TempDir::new("concurrent-tidy")?;
    let threads = ["alpha", "beta"]
        .into_iter()
        .map(|name| {
            let root = dir.path().to_path_buf();
            std::thread::spawn(move || -> io::Result<()> {
                for _ in 0..80 {
                    let (helpers, lease) = Helpers::open(&root, OsStr::new(name), &|| Ok(None))?;
                    lease.release(&helpers.locks);
                    helpers.tidy();
                }
                Ok(())
            })
        })
        .collect::<Vec<_>>();

    for thread in threads {
        thread
            .join()
            .map_err(|_| io::Error::other("worker thread panicked"))??;
    }
    assert!(!dir.path().join(PRIVATE_DIRECTORY).exists());
    Ok(())
}

#[test]
fn failed_open_after_creating_private_directory_tidies_it() -> TestResult {
    let dir = TempDir::new("failed-open-tidy")?;
    let too_long = "a".repeat(300);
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
fn directory_made_non_private_before_remove_is_not_marked_by_tidy() -> TestResult {
    let dir = TempDir::new("made-non-private")?;
    let (helpers, lease) = Helpers::open(dir.path(), OsStr::new("report"), &|| Ok(None))?;
    lease.release(&helpers.locks);
    let private = dir.path().join(PRIVATE_DIRECTORY);

    helpers.tidy_with(|| {
        let status = std::process::Command::new("icacls")
            .arg(&private)
            .args(["/grant", "*S-1-1-0:(OI)(CI)(R)"])
            .stdout(std::process::Stdio::null())
            .status();
        assert!(status.is_ok_and(|s| s.success()));
        let _written = std::fs::write(private.join("sentinel"), b"keep");
    });

    assert!(
        !private.join(CREATED).exists(),
        "tidy must not restore created marker into a directory that is no longer private"
    );
    assert_eq!(std::fs::read(private.join("sentinel"))?, b"keep");
    Ok(())
}
