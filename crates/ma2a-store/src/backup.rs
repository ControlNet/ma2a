use std::{fs, io, path::Path, time::Duration};

use rusqlite::backup::Backup;

#[cfg(windows)]
use crate::permissions;
use crate::{Repository, StoreError};

impl Repository {
    /// Creates a consistent online `SQLite` backup while the source remains open.
    ///
    /// The destination file is created exclusively (`0600` on Unix, protected current-user-and-
    /// SYSTEM ACL on Windows), populated through `SQLite`'s online backup API, and checked with
    /// `PRAGMA integrity_check`. On failure the newly created file is removed; an existing
    /// destination is refused and left untouched.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the destination already exists, backup I/O fails, or the
    /// completed backup fails its integrity check.
    pub fn backup_to(&self, destination: &Path) -> Result<(), StoreError> {
        #[cfg(windows)]
        let destination = permissions::verbatim_path(destination)?;
        #[cfg(windows)]
        let destination = destination.as_path();
        create_private(destination)?;
        let written = self.write_backup(destination);
        if written.is_err() {
            let _removed = fs::remove_file(destination);
        }
        written
    }

    fn write_backup(&self, destination: &Path) -> Result<(), StoreError> {
        let mut destination_connection = crate::repository::open_sqlite_connection(destination)?;
        let backup = Backup::new(&self.connection, &mut destination_connection)?;
        backup.run_to_completion(128, Duration::from_millis(1), None)?;
        drop(backup);
        let integrity = destination_connection
            .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?;
        destination_connection
            .close()
            .map_err(|(_, error)| StoreError::from(error))?;
        if integrity != "ok" {
            return Err(StoreError::SchemaMismatch {
                detail: "online backup integrity_check failed",
            });
        }
        Ok(())
    }
}

const fn already_exists() -> StoreError {
    StoreError::SchemaMismatch {
        detail: "backup destination already exists",
    }
}

/// Creates `path` exclusively with owner-only permissions.
#[cfg(unix)]
fn create_private(path: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::OpenOptionsExt as _;

    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => {
            drop(file);
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(already_exists()),
        Err(error) => Err(error.into()),
    }
}

/// Creates `path` exclusively under the protected current-user-and-SYSTEM ACL.
#[cfg(windows)]
fn create_private(path: &Path) -> Result<(), StoreError> {
    match permissions::create_new_private_file(path, "SQLite backup") {
        Ok(file) => {
            drop(file);
            Ok(())
        }
        Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
            Err(already_exists())
        }
        Err(error) => Err(error),
    }
}
