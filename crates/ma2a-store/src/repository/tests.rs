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

#[cfg(windows)]
#[test]
fn cold_start_opens_and_reopens_long_state_path_with_wal() -> TestResult {
    use std::os::windows::ffi::OsStrExt as _;

    let base = std::env::temp_dir().join(format!("ma2a-repo-wal-long-{}", std::process::id()));
    if let Ok(canon) = fs::canonicalize(&base) {
        let _stale = fs::remove_dir_all(&canon);
    }
    let _stale = fs::remove_dir_all(&base);
    fs::create_dir(&base)?;
    let canon_base = fs::canonicalize(&base)?;

    // Case 1: database_path fits below MAX_PATH (257 UTF-16 units) while `-wal` / `-shm` cross it.
    let db_suffix_len = "\\state-v1.sqlite3".encode_utf16().count();
    let base_len = base.as_os_str().encode_wide().count();
    let target_state_len = 257_usize.saturating_sub(db_suffix_len);
    let pad_len = target_state_len.saturating_sub(base_len + 1).max(32);
    let wal_crossing_state = base.join("w".repeat(pad_len));
    let wal_crossing_db = StoreConfig::new(&wal_crossing_state).database_path();
    let db_len = wal_crossing_db.as_os_str().encode_wide().count();
    assert!(db_len < 260, "expected db_len < 260, got {db_len}");
    assert!(
        db_len + 4 >= 260,
        "expected wal_len >= 260, got {}",
        db_len + 4
    );

    let wal_config = StoreConfig::new(&wal_crossing_state);
    let repository = Repository::open(&wal_config)?;
    repository.connection.execute(
        "UPDATE runtime_metadata SET revision = 7 WHERE singleton = 1",
        [],
    )?;
    assert_eq!(
        repository.database_settings()?.journal_mode.to_lowercase(),
        "wal"
    );
    drop(repository);
    let reopened = Repository::open(&wal_config)?;
    assert_eq!(reopened.revision()?, 7);
    drop(reopened);

    // Case 2: non-verbatim state_dir (< 248) whose database_path itself crosses MAX_PATH (>= 260).
    let long_db_state = base.join("d".repeat((246_usize.saturating_sub(base_len + 1)).max(32)));
    let long_db_len = StoreConfig::new(&long_db_state)
        .database_path()
        .as_os_str()
        .encode_wide()
        .count();
    assert!(
        long_db_len >= 260,
        "expected long_db_len >= 260, got {long_db_len}"
    );
    let long_db_config = StoreConfig::new(&long_db_state);
    let long_db_repo = Repository::open(&long_db_config)?;
    long_db_repo.connection.execute(
        "UPDATE runtime_metadata SET revision = 8 WHERE singleton = 1",
        [],
    )?;
    drop(long_db_repo);
    let long_db_reopened = Repository::open(&long_db_config)?;
    assert_eq!(long_db_reopened.revision()?, 8);
    drop(long_db_reopened);

    // Case 3: verbatim state_dir exceeding both MAX_PATH and the default win32 VFS mxPathname (1040).
    let mut deep = canon_base.clone();
    for _ in 0..6 {
        deep = deep.join("d".repeat(200));
    }
    assert!(deep.to_string_lossy().len() > 1100);
    let deep_config = StoreConfig::new(&deep);
    let deep_repo = Repository::open(&deep_config)?;
    deep_repo.connection.execute(
        "UPDATE runtime_metadata SET revision = 9 WHERE singleton = 1",
        [],
    )?;
    drop(deep_repo);
    let deep_reopened = Repository::open(&deep_config)?;
    assert_eq!(deep_reopened.revision()?, 9);
    drop(deep_reopened);

    fs::remove_dir_all(&canon_base)?;
    Ok(())
}

#[cfg(windows)]
#[test]
fn online_backup_succeeds_in_long_private_directory() -> TestResult {
    use std::os::windows::ffi::OsStrExt as _;

    use rusqlite::{Connection, OpenFlags};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _cleanup = fs::remove_dir_all(&self.0);
        }
    }

    let base = std::env::temp_dir().join(format!("ma2a-repo-backup-long-{}", std::process::id()));
    if let Ok(canon) = fs::canonicalize(&base) {
        let _stale = fs::remove_dir_all(&canon);
    }
    let _stale = fs::remove_dir_all(&base);
    fs::create_dir(&base)?;
    let canon_base = fs::canonicalize(&base)?;
    let _cleanup = Cleanup(canon_base.clone());

    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    // Case 1: verbatim directory exceeding both MAX_PATH and the default win32 VFS mxPathname (1040).
    let mut deep = canon_base;
    for _ in 0..6 {
        deep = deep.join("d".repeat(200));
    }
    assert!(deep.to_string_lossy().len() > 1100);
    let deep_config = StoreConfig::new(&deep);
    let deep_repo = Repository::open(&deep_config)?;
    deep_repo.connection.execute(
        "UPDATE runtime_metadata SET revision = 11 WHERE singleton = 1",
        [],
    )?;
    let deep_backup = deep.join("backup.sqlite3");
    deep_repo.backup_to(&deep_backup)?;
    permissions::validate_private_file(&deep_backup, "SQLite backup")?;

    let reopened = Connection::open_with_flags_and_vfs(&deep_backup, flags, "win32-longpath")?;
    assert_eq!(
        reopened.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?,
        "ok"
    );
    assert_eq!(
        reopened.query_row(
            "SELECT revision FROM runtime_metadata WHERE singleton = 1",
            [],
            |row| row.get::<_, u64>(0),
        )?,
        11
    );
    drop((reopened, deep_repo));

    // Case 2: non-verbatim destination whose staging path crosses MAX_PATH.
    let base_len = base.as_os_str().encode_wide().count();
    let pad_len = 220_usize.saturating_sub(base_len + 1).max(32);
    let long_state = base.join("b".repeat(pad_len));
    let long_config = StoreConfig::new(&long_state);
    let long_repo = Repository::open(&long_config)?;
    long_repo.connection.execute(
        "UPDATE runtime_metadata SET revision = 12 WHERE singleton = 1",
        [],
    )?;
    let long_backup = long_state.join("backup.sqlite3");
    assert!(
        long_state
            .join(".ma2a-backup-0123456789abcdef0123456789abcdef")
            .join("backup.sqlite-journal")
            .as_os_str()
            .encode_wide()
            .count()
            >= 260
    );
    long_repo.backup_to(&long_backup)?;
    let long_verbatim = permissions::verbatim_path(&long_backup)?;
    permissions::validate_private_file(&long_verbatim, "SQLite backup")?;
    let long_reopened =
        Connection::open_with_flags_and_vfs(&long_verbatim, flags, "win32-longpath")?;
    assert_eq!(
        long_reopened.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?,
        "ok"
    );
    assert_eq!(
        long_reopened.query_row(
            "SELECT revision FROM runtime_metadata WHERE singleton = 1",
            [],
            |row| row.get::<_, u64>(0),
        )?,
        12
    );
    drop((long_reopened, long_repo));

    Ok(())
}
