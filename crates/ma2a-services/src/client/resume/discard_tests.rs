use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use ma2a_core::service::ContentIdentity;
use tokio::io::AsyncWriteExt as _;

use super::{Partial, partial_path};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> io::Result<Self> {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ma2a-discard-{label}-{}-{id}", std::process::id()));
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

fn sidecar_path(destination: &Path) -> io::Result<PathBuf> {
    let mut os = partial_path(destination)?.into_os_string();
    os.push(".meta");
    Ok(PathBuf::from(os))
}

async fn prepared_partial(destination: &Path, payload: &[u8]) -> TestResult<Partial> {
    let mut partial = Partial::open(destination, "peer docs:/report", false).await?;
    partial
        .begin(ContentIdentity::new(
            u64::try_from(payload.len()).unwrap_or(0),
            1,
        ))
        .await?;
    partial.sink().0.write_all(payload).await?;
    partial.flush().await?;
    Ok(partial)
}

#[tokio::test]
async fn cleanup_keeps_sidecar_when_non_empty_part_removal_fails() -> TestResult {
    let dir = TempDir::new("cleanup-part-fail")?;
    let destination = dir.path().join("report");
    let part = partial_path(&destination)?;
    let sidecar = sidecar_path(&destination)?;
    let partial = prepared_partial(&destination, b"non-empty-partial-content").await?;
    std::fs::write(&destination, b"already-present")?;

    partial.with_helpers_mut(|helpers| {
        helpers.directory.set_remove_hook(|name| {
            if name.to_string_lossy().ends_with(".ma2a-part") {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            Ok(())
        });
    });

    let err = partial
        .finish_or_discard(false)
        .await
        .err()
        .ok_or_else(|| io::Error::other("publish must fail when destination already exists"))?;
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert!(part.exists(), "partial file stays when remove_file fails");
    assert!(
        sidecar.exists(),
        "sidecar must stay intact when removing non-empty partial file failed"
    );

    let reopened = Partial::open(&destination, "peer docs:/report", false).await?;
    reopened.discard().await?;
    Ok(())
}

#[tokio::test]
async fn cleanup_syncs_directory_before_unlinking_sidecar() -> TestResult {
    let dir = TempDir::new("cleanup-sync")?;
    let destination = dir.path().join("report");
    let part = partial_path(&destination)?;
    let sidecar = sidecar_path(&destination)?;
    let partial = prepared_partial(&destination, b"non-empty-partial-content").await?;
    std::fs::write(&destination, b"already-present")?;

    let synced = Arc::new(AtomicBool::new(false));
    let synced_flag = Arc::clone(&synced);
    let part_check = part.clone();
    let sidecar_check = sidecar.clone();
    partial.with_helpers_mut(|helpers| {
        helpers.directory.set_sync_hook(move || {
            assert!(
                !part_check.exists(),
                "partial file must be removed before directory sync"
            );
            assert!(
                sidecar_check.exists(),
                "sidecar must stay intact until directory sync completes"
            );
            synced_flag.store(true, Ordering::SeqCst);
            Ok(())
        });
    });

    let err = partial
        .finish_or_discard(false)
        .await
        .err()
        .ok_or_else(|| io::Error::other("publish must fail when destination already exists"))?;
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert!(
        synced.load(Ordering::SeqCst),
        "cleanup must sync helper directory between removing part and sidecar"
    );
    assert!(!sidecar.exists());
    Ok(())
}

#[tokio::test]
async fn cleanup_keeps_sidecar_when_directory_sync_fails() -> TestResult {
    let dir = TempDir::new("cleanup-sync-fail")?;
    let destination = dir.path().join("report");
    let sidecar = sidecar_path(&destination)?;
    let partial = prepared_partial(&destination, b"non-empty-partial-content").await?;
    std::fs::write(&destination, b"already-present")?;

    partial.with_helpers_mut(|helpers| {
        helpers.directory.set_fail_sync();
    });

    let err = partial
        .finish_or_discard(false)
        .await
        .err()
        .ok_or_else(|| io::Error::other("publish must fail when destination already exists"))?;
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert!(
        sidecar.exists(),
        "sidecar must stay intact when helper directory sync fails after removing part"
    );

    let reopened = Partial::open(&destination, "peer docs:/report", false).await?;
    reopened.discard().await?;
    Ok(())
}

#[tokio::test]
async fn discard_syncs_directory_before_unlinking_sidecar() -> TestResult {
    let dir = TempDir::new("discard-sync")?;
    let destination = dir.path().join("report");
    let part = partial_path(&destination)?;
    let sidecar = sidecar_path(&destination)?;
    let partial = prepared_partial(&destination, b"non-empty-partial-content").await?;

    let order = Arc::new(Mutex::new(Vec::new()));
    let order_hook = Arc::clone(&order);
    let part_check = part.clone();
    let sidecar_check = sidecar.clone();
    partial.with_helpers_mut(|helpers| {
        helpers.directory.set_sync_hook(move || {
            assert!(
                !part_check.exists(),
                "partial file must be removed before directory sync"
            );
            assert!(
                sidecar_check.exists(),
                "sidecar must stay intact until directory sync completes"
            );
            order_hook
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("sync");
            Ok(())
        });
    });

    partial.discard().await?;
    assert_eq!(
        *order.lock().unwrap_or_else(PoisonError::into_inner),
        vec!["sync"]
    );
    assert!(!part.exists());
    assert!(!sidecar.exists());
    Ok(())
}

#[tokio::test]
async fn discard_keeps_sidecar_when_directory_sync_fails() -> TestResult {
    let dir = TempDir::new("discard-sync-fail")?;
    let destination = dir.path().join("report");
    let sidecar = sidecar_path(&destination)?;
    let partial = prepared_partial(&destination, b"non-empty-partial-content").await?;

    partial.with_helpers_mut(|helpers| {
        helpers.directory.set_fail_sync();
    });

    let result = partial.discard().await;
    assert!(
        result.is_err(),
        "discard must fail when helper directory sync fails after removing non-empty part"
    );
    assert!(
        sidecar.exists(),
        "sidecar must stay intact when helper directory sync fails"
    );

    let reopened = Partial::open(&destination, "peer docs:/report", false).await?;
    reopened.discard().await?;
    Ok(())
}

#[tokio::test]
async fn discard_keeps_sidecar_when_part_removal_fails() -> TestResult {
    let dir = TempDir::new("discard-part-fail")?;
    let destination = dir.path().join("report");
    let part = partial_path(&destination)?;
    let sidecar = sidecar_path(&destination)?;
    let partial = prepared_partial(&destination, b"non-empty-partial-content").await?;

    partial.with_helpers_mut(|helpers| {
        helpers.directory.set_remove_hook(|name| {
            if name.to_string_lossy().ends_with(".ma2a-part") {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            Ok(())
        });
    });

    let err =
        partial.discard().await.err().ok_or_else(|| {
            io::Error::other("discard must fail when removing partial file fails")
        })?;
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert!(part.exists());
    assert!(
        sidecar.exists(),
        "sidecar must stay intact when removing non-empty partial file failed"
    );

    let reopened = Partial::open(&destination, "peer docs:/report", false).await?;
    reopened.discard().await?;
    Ok(())
}
