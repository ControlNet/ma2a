use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Transaction};

use crate::{
    DatabaseSettings, EndpointRecord, KeyKind, KeyReference, KeyStore, SpaceRecord, StoreConfig,
    StoreError, migrations, permissions,
};
use ma2a_core::{SignedSpaceGenesisV1, SpaceChain};

#[cfg(test)]
mod tests;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Synchronous `SQLite` repository intended for a dedicated blocking owner.
pub struct Repository {
    pub(crate) connection: Connection,
    pub(crate) key_store: KeyStore,
}

impl Repository {
    /// Opens, migrates, and fail-closed validates one current-user store.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when filesystem protections, database setup,
    /// migration, schema validation, or protected-key references are invalid.
    pub fn open(config: &StoreConfig) -> Result<Self, StoreError> {
        Self::open_with_after_open(config, |_| Ok(()))
    }

    fn open_with_after_open(
        config: &StoreConfig,
        after_sqlite_open: impl FnOnce(&std::path::Path) -> Result<(), StoreError>,
    ) -> Result<Self, StoreError> {
        let key_store = KeyStore::open(config.state_dir())?;
        let database_path = config.database_path();
        #[cfg(windows)]
        let database_path = permissions::verbatim_path(&database_path)?;
        // `exists` follows a dangling symlink to "missing", and SQLite would then create its
        // target; anything at this name, a link included, must pass validation first.
        match std::fs::symlink_metadata(&database_path) {
            Ok(_) => permissions::validate_private_file(&database_path, "SQLite database")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match permissions::create_new_private_file(&database_path, "SQLite database") {
                    Ok(file) => drop(file),
                    Err(StoreError::Io(error))
                        if error.kind() == std::io::ErrorKind::AlreadyExists =>
                    {
                        permissions::validate_private_file(&database_path, "SQLite database")?;
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error.into()),
        }
        let mut connection = open_sqlite_connection(&database_path)?;
        after_sqlite_open(&database_path)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        connection.pragma_update(None, "foreign_keys", true)?;
        let version = migrations::current_version(&connection)?;
        if version > migrations::SCHEMA_VERSION {
            return Err(StoreError::FutureSchema {
                found: version,
                supported: migrations::SCHEMA_VERSION,
            });
        }
        let journal_mode =
            connection.pragma_update_and_check(None, "journal_mode", "WAL", |row| {
                row.get::<_, String>(0)
            })?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::SchemaMismatch {
                detail: "SQLite refused WAL journal mode",
            });
        }
        connection.pragma_update(None, "synchronous", "FULL")?;
        migrations::migrate(&mut connection)?;
        let repository = Self {
            connection,
            key_store,
        };
        repository.validate_key_references()?;
        repository.validate_space_chains()?;
        Ok(repository)
    }

    /// Returns the current monotonic Runtime state revision.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `SQLite` cannot read runtime metadata.
    pub fn revision(&self) -> Result<u64, StoreError> {
        Ok(self.connection.query_row(
            "SELECT revision FROM runtime_metadata WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?)
    }

    /// Loads the one persisted Runtime Endpoint identity, if initialized.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the row is malformed or cannot be read.
    pub fn endpoint(&self) -> Result<Option<EndpointRecord>, StoreError> {
        let row = self
            .connection
            .query_row(
                "SELECT endpoint_id, endpoint_key_ref FROM endpoints WHERE singleton = 1",
                [],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        row.map_or(Ok(None), |(endpoint_bytes, reference)| {
            let endpoint_id =
                ma2a_core::EndpointId::try_from(endpoint_bytes.as_slice()).map_err(|_| {
                    StoreError::SchemaMismatch {
                        detail: "persisted Endpoint identity is not a valid Iroh public key",
                    }
                })?;
            Ok(Some(EndpointRecord::new(
                endpoint_id,
                KeyReference::parse(&reference)?,
            )))
        })
    }

    /// Reads the effective safety settings from this `SQLite` connection.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `SQLite` cannot read a connection setting.
    pub fn database_settings(&self) -> Result<DatabaseSettings, StoreError> {
        Ok(DatabaseSettings {
            journal_mode: self
                .connection
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))?,
            foreign_keys: self
                .connection
                .query_row("PRAGMA foreign_keys", [], |row| row.get(0))?,
            busy_timeout_ms: self
                .connection
                .query_row("PRAGMA busy_timeout", [], |row| row.get(0))?,
        })
    }

    /// Stores the one Runtime Endpoint identity and protected-key reference atomically.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the protected key is unavailable or the
    /// transaction cannot be committed.
    pub fn set_endpoint(&mut self, endpoint: &EndpointRecord) -> Result<u64, StoreError> {
        self.key_store
            .validate_reference(KeyKind::Endpoint, &endpoint.key_reference)?;
        let transaction = self.immediate()?;
        transaction.execute(
            "INSERT INTO endpoints(singleton, endpoint_id, endpoint_key_ref) VALUES (1, ?1, ?2)
             ON CONFLICT(singleton) DO UPDATE SET endpoint_id = excluded.endpoint_id,
             endpoint_key_ref = excluded.endpoint_key_ref",
            (
                endpoint.endpoint_id.as_bytes().as_slice(),
                endpoint.key_reference.as_str(),
            ),
        )?;
        let revision = increment_revision(&transaction)?;
        transaction.commit()?;
        Ok(revision)
    }

    /// Stores imported public Space genesis without local authority material.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the transaction cannot be committed.
    pub fn create_space(&mut self, space: &SpaceRecord) -> Result<u64, StoreError> {
        let genesis = SignedSpaceGenesisV1::from_canonical_bytes(&space.genesis_cbor)?;
        if genesis.space_id() != space.space_id {
            return Err(StoreError::SchemaMismatch {
                detail: "Space record identifier does not match signed genesis",
            });
        }
        let chain = SpaceChain::from_genesis(genesis)?;
        self.persist_space_chain(&chain)?
            .revision()
            .ok_or(StoreError::SchemaMismatch {
                detail: "Space genesis was already present",
            })
    }

    pub(crate) fn immediate(&mut self) -> Result<Transaction<'_>, StoreError> {
        Ok(self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?)
    }

    fn validate_key_references(&self) -> Result<(), StoreError> {
        let endpoint_reference = self
            .connection
            .query_row(
                "SELECT endpoint_key_ref FROM endpoints WHERE singleton = 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(value) = endpoint_reference {
            self.key_store
                .validate_reference(KeyKind::Endpoint, &KeyReference::parse(&value)?)?;
        }
        let mut statement = self
            .connection
            .prepare("SELECT authority_key_ref FROM spaces WHERE authority_key_ref IS NOT NULL")?;
        let references = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for value in references {
            self.key_store
                .validate_reference(KeyKind::SpaceAuthority, &KeyReference::parse(&value)?)?;
        }
        Ok(())
    }
}

impl std::fmt::Debug for Repository {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Repository { synchronous: true }")
    }
}

pub(crate) fn open_sqlite_connection(path: &std::path::Path) -> Result<Connection, StoreError> {
    #[cfg(windows)]
    let path = permissions::verbatim_path(path)?;
    #[cfg(windows)]
    let path = path.as_path();
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    #[cfg(windows)]
    let connection = Connection::open_with_flags_and_vfs(path, flags, "win32-longpath")?;
    #[cfg(not(windows))]
    let connection = Connection::open_with_flags(path, flags)?;
    Ok(connection)
}

pub(crate) fn increment_revision(transaction: &Transaction<'_>) -> Result<u64, StoreError> {
    transaction.execute(
        "UPDATE runtime_metadata SET revision = revision + 1 WHERE singleton = 1",
        [],
    )?;
    Ok(transaction.query_row(
        "SELECT revision FROM runtime_metadata WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?)
}

use rusqlite::OptionalExtension as _;
