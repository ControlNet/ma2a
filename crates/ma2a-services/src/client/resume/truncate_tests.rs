use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use ma2a_core::service::ContentIdentity;
use tokio::io::AsyncWriteExt as _;

use super::{Partial, SyncPart, partial_path};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> io::Result<Self> {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ma2a-trunc-{label}-{}-{id}", std::process::id()));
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

struct HookSync<'a> {
    sidecar: &'a Path,
    synced: &'a AtomicBool,
    fail: bool,
}

impl SyncPart for HookSync<'_> {
    async fn sync_part(self, file: &tokio::fs::File) -> io::Result<()> {
        assert_eq!(
            file.metadata().await?.len(),
            0,
            "partial file must be truncated before syncing"
        );
        assert!(
            self.sidecar.exists(),
            "sidecar must still exist when syncing truncated partial file"
        );
        self.synced.store(true, Ordering::SeqCst);
        if self.fail {
            return Err(io::Error::other("injected partial sync failure"));
        }
        file.sync_all().await
    }
}

async fn seed_partial(destination: &Path) -> TestResult {
    let mut first = Partial::open(destination, "peer docs:/report", false).await?;
    first.begin(ContentIdentity::new(100, 1)).await?;
    first.sink().0.write_all(b"prefix-bytes").await?;
    first.sink().0.flush().await?;
    drop(first);
    Ok(())
}

#[tokio::test]
async fn open_blocking_syncs_truncated_partial_before_unlinking_sidecar() -> TestResult {
    let dir = TempDir::new("open-sync")?;
    let destination = dir.path().join("report");
    seed_partial(&destination).await?;
    let sidecar = sidecar_path(&destination)?;
    let part = partial_path(&destination)?;

    // Failure case: when syncing the truncated partial file fails, open fails and keeps sidecar.
    let synced_fail = AtomicBool::new(false);
    let failed = Partial::open_blocking_with(
        &destination,
        ("peer docs:/report".to_owned(), false),
        (&|| Ok(None), |file| {
            assert_eq!(file.metadata()?.len(), 0);
            assert!(sidecar.exists());
            synced_fail.store(true, Ordering::SeqCst);
            Err(io::Error::other("injected partial sync failure"))
        }),
    );
    assert!(
        failed.is_err(),
        "open must fail when syncing truncated partial file fails"
    );
    assert!(synced_fail.load(Ordering::SeqCst), "sync must be attempted");
    assert!(
        sidecar.exists(),
        "sidecar must stay intact when truncation sync fails"
    );
    assert_eq!(std::fs::metadata(&part)?.len(), 0);

    // Success case: sync runs while sidecar still exists, then sidecar is removed.
    let synced_ok = AtomicBool::new(false);
    let opened = Partial::open_blocking_with(
        &destination,
        ("peer docs:/report".to_owned(), false),
        (&|| Ok(None), |file| {
            assert_eq!(file.metadata()?.len(), 0);
            assert!(sidecar.exists());
            synced_ok.store(true, Ordering::SeqCst);
            file.sync_all()
        }),
    )?;
    assert!(synced_ok.load(Ordering::SeqCst), "sync must run");
    assert!(!sidecar.exists(), "sidecar must be removed after sync");
    opened.discard().await?;
    Ok(())
}

#[tokio::test]
async fn restart_syncs_truncated_partial_before_unlinking_sidecar() -> TestResult {
    let dir = TempDir::new("restart-sync")?;
    let destination = dir.path().join("report");
    seed_partial(&destination).await?;
    let sidecar = sidecar_path(&destination)?;
    let part = partial_path(&destination)?;

    let mut resumed = Partial::open(&destination, "peer docs:/report", true).await?;
    assert_eq!(resumed.offset(), 12);

    // Failure case: sync error aborts restart before unlinking sidecar.
    let synced_fail = AtomicBool::new(false);
    let failed = resumed
        .restart_with(HookSync {
            sidecar: &sidecar,
            synced: &synced_fail,
            fail: true,
        })
        .await;
    assert!(
        failed.is_err(),
        "restart must fail when syncing truncated partial file fails"
    );
    assert!(synced_fail.load(Ordering::SeqCst), "sync must be attempted");
    assert!(
        sidecar.exists(),
        "sidecar must stay intact when restart truncation sync fails"
    );
    assert_eq!(std::fs::metadata(&part)?.len(), 0);

    // Success case: sync runs while sidecar still exists, then sidecar is removed.
    let synced_ok = AtomicBool::new(false);
    resumed
        .restart_with(HookSync {
            sidecar: &sidecar,
            synced: &synced_ok,
            fail: false,
        })
        .await?;
    assert!(synced_ok.load(Ordering::SeqCst), "sync must run");
    assert!(!sidecar.exists(), "sidecar must be removed after sync");
    assert_eq!(resumed.offset(), 0);
    assert_eq!(resumed.identity(), None);
    resumed.discard().await?;
    Ok(())
}
