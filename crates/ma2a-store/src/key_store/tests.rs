use std::{
    cell::Cell,
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use super::{
    FilesystemPublication, KeyKind, KeyMaterial, KeyReference, KeyStore, MAX_TEMP_ATTEMPTS,
    PublicationOperations, StoreError, permissions, sync_parent,
};

static NEXT_STATE: AtomicU64 = AtomicU64::new(0);

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

struct TestState {
    path: PathBuf,
}

impl TestState {
    fn new() -> Result<Self, StoreError> {
        let serial = NEXT_STATE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ma2a-key-cleanup-{}-{serial}", std::process::id()));
        permissions::ensure_private_dir(&path, "test state directory")?;
        Ok(Self { path })
    }
}

impl Drop for TestState {
    fn drop(&mut self) {
        let _cleanup_result = fs::remove_dir_all(&self.path);
    }
}

struct CleanupDeniedOperations {
    published: Cell<bool>,
    parent_sync_reached: Cell<bool>,
    destination_validated: Cell<bool>,
}

impl CleanupDeniedOperations {
    const fn new() -> Self {
        Self {
            published: Cell::new(false),
            parent_sync_reached: Cell::new(false),
            destination_validated: Cell::new(false),
        }
    }
}

impl PublicationOperations for CleanupDeniedOperations {
    fn hard_link(&self, temporary: &Path, destination: &Path) -> io::Result<()> {
        fs::hard_link(temporary, destination)?;
        self.published.set(true);
        Ok(())
    }

    fn remove_temporary(&self, temporary: &Path) -> io::Result<()> {
        if self.published.get() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected post-publication cleanup denial",
            ));
        }
        fs::remove_file(temporary)
    }

    fn sync_parent(&self, destination: &Path) -> Result<(), StoreError> {
        self.parent_sync_reached.set(true);
        sync_parent(destination)
    }

    fn validate_destination(&self, destination: &Path) -> Result<(), StoreError> {
        permissions::validate_private_file(destination, "protected-key file")?;
        self.destination_validated.set(true);
        Ok(())
    }
}

#[test]
fn temporary_cleanup_failure_after_publication_is_non_fatal_and_retry_cannot_replace() -> TestResult
{
    // Given
    let state = TestState::new()?;
    let store = KeyStore::open(&state.path)?;
    let reference = KeyReference::parse("post-publication-cleanup")?;
    let original = [0x31; 32];
    let replacement = [0x52; 32];
    let operations = CleanupDeniedOperations::new();

    // When
    let first_result = store.write_with_operations(
        KeyMaterial::new(KeyKind::Endpoint, &reference, &original),
        &operations,
    );

    // Then
    assert!(first_result.is_ok());
    assert!(operations.parent_sync_reached.get());
    assert!(operations.destination_validated.get());
    let destination = store.path_for(KeyKind::Endpoint, &reference);
    assert_eq!(
        store.read(KeyKind::Endpoint, &reference)?.as_ref(),
        original
    );
    permissions::validate_private_file(&destination, "protected-key file")?;

    let aliases = fs::read_dir(
        destination
            .parent()
            .ok_or(StoreError::InvalidStateDirectory)?,
    )?
    .map(|entry| entry.map(|value| value.path()))
    .collect::<Result<Vec<_>, _>>()?;
    let temporary_aliases = aliases
        .iter()
        .filter(|path| **path != destination)
        .collect::<Vec<_>>();
    assert!(temporary_aliases.len() <= 1);
    for alias in temporary_aliases {
        permissions::validate_private_file(alias, "protected-key temporary file")?;
        assert_eq!(fs::read(alias)?, original);
    }

    let retry = store.write(KeyMaterial::new(
        KeyKind::Endpoint,
        &reference,
        &replacement,
    ));
    assert!(matches!(retry, Err(StoreError::ProtectedKeyAlreadyExists)));
    assert_eq!(
        store.read(KeyKind::Endpoint, &reference)?.as_ref(),
        original
    );
    Ok(())
}

#[test]
fn temporary_key_file_is_private_on_creation_and_leftover_does_not_block_open() -> TestResult {
    // Given
    let state = TestState::new()?;
    let store = KeyStore::open(&state.path)?;
    let reference = KeyReference::parse("leftover-temp")?;
    let destination = store.path_for(KeyKind::Endpoint, &reference);
    let temporary = destination.with_extension(format!("tmp-{}-leftover", std::process::id()));

    // When: creating the temporary file and stopping immediately (simulating a crash before write
    // or publication).
    let file = permissions::create_new_private_file(&temporary, "protected-key temporary file")?;
    drop(file);

    // Then: the file already satisfies private-file validation and does not block KeyStore::open.
    permissions::validate_private_file(&temporary, "protected-key temporary file")?;
    let reopened = KeyStore::open(&state.path)?;
    assert_eq!(
        reopened.path_for(KeyKind::Endpoint, &reference),
        destination
    );
    Ok(())
}

#[test]
fn formatting_a_key_write_request_never_shows_its_secret() -> TestResult {
    // Synthetic secret bytes, distinctive in both decimal and hexadecimal.
    let secret = [0xa7_u8; 32];
    let reference = KeyReference::parse("debug-probe")?;
    for kind in [KeyKind::Endpoint, KeyKind::SpaceAuthority] {
        let material = KeyMaterial::new(kind, &reference, &secret);
        for shown in [format!("{material:?}"), format!("{material:#?}")] {
            assert!(!shown.contains("167"), "{shown}");
            assert!(!shown.to_ascii_lowercase().contains("a7"), "{shown}");
            assert!(shown.contains("debug-probe"), "{shown}");
        }
    }
    Ok(())
}

struct SerialPublication(AtomicU64);

impl SerialPublication {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }
}

impl PublicationOperations for SerialPublication {
    fn next_serial(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed)
    }

    fn hard_link(&self, temporary: &Path, destination: &Path) -> io::Result<()> {
        FilesystemPublication.hard_link(temporary, destination)
    }

    fn remove_temporary(&self, temporary: &Path) -> io::Result<()> {
        FilesystemPublication.remove_temporary(temporary)
    }

    fn sync_parent(&self, destination: &Path) -> Result<(), StoreError> {
        FilesystemPublication.sync_parent(destination)
    }

    fn validate_destination(&self, destination: &Path) -> Result<(), StoreError> {
        FilesystemPublication.validate_destination(destination)
    }
}

#[test]
fn write_retries_past_colliding_temporary_files_without_removing_them() -> TestResult {
    let state = TestState::new()?;
    let store = KeyStore::open(&state.path)?;
    let reference = KeyReference::parse("temp-collision")?;
    let destination = store.path_for(KeyKind::Endpoint, &reference);
    let collision_zero = destination.with_extension(format!("tmp-{}-0", std::process::id()));
    let collision_one = destination.with_extension(format!("tmp-{}-1", std::process::id()));
    drop(permissions::create_new_private_file(
        &collision_zero,
        "stale temporary file",
    )?);
    drop(permissions::create_new_private_file(
        &collision_one,
        "stale temporary file",
    )?);
    let secret = [0x44; 32];

    store.write_with_operations(
        KeyMaterial::new(KeyKind::Endpoint, &reference, &secret),
        &SerialPublication::new(),
    )?;

    assert_eq!(store.read(KeyKind::Endpoint, &reference)?.as_ref(), secret);
    assert!(collision_zero.exists());
    assert!(collision_one.exists());

    let blocked = KeyReference::parse("temp-collision-exhausted")?;
    let blocked_dest = store.path_for(KeyKind::Endpoint, &blocked);
    let mut occupied = Vec::new();
    for index in 0..MAX_TEMP_ATTEMPTS {
        let collision = blocked_dest.with_extension(format!("tmp-{}-{index}", std::process::id()));
        drop(permissions::create_new_private_file(
            &collision,
            "stale temporary file",
        )?);
        occupied.push(collision);
    }
    let exhausted = store.write_with_operations(
        KeyMaterial::new(KeyKind::Endpoint, &blocked, &secret),
        &SerialPublication::new(),
    );
    assert!(
        matches!(exhausted, Err(StoreError::Io(ref error)) if error.kind() == io::ErrorKind::AlreadyExists),
        "{exhausted:?}"
    );
    for collision in &occupied {
        assert!(collision.exists());
    }
    Ok(())
}
