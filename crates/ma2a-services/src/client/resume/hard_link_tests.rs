use std::{
    fs::Permissions,
    io,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use ma2a_core::service::ContentIdentity;
use tokio::io::AsyncWriteExt as _;

use super::{PRIVATE_DIRECTORY, Partial, partial_path};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> io::Result<Self> {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ma2a-link-{label}-{}-{id}", std::process::id()));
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
        let private = self.0.join(PRIVATE_DIRECTORY);
        let _restored = std::fs::set_permissions(&private, Permissions::from_mode(0o700));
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

fn force_fallback_with_failed_part_unlink(partial: &Partial) {
    partial.with_helpers_mut(|helpers| {
        helpers.directory.set_force_hard_link_fallback();
        helpers.directory.set_remove_hook(|name| {
            if name.to_string_lossy().ends_with(".ma2a-part") {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            Ok(())
        });
    });
}

#[tokio::test]
async fn hard_link_fallback_unlink_failure_reports_publication_and_preserves_destination()
-> TestResult {
    let dir = TempDir::new("unlink-fail")?;
    let destination = dir.path().join("report");
    let part = partial_path(&destination)?;
    let sidecar = sidecar_path(&destination)?;
    let payload1 = b"completed-first-download";

    let partial = prepared_partial(&destination, payload1).await?;
    force_fallback_with_failed_part_unlink(&partial);

    let err = partial
        .finish(false)
        .await
        .err()
        .ok_or_else(|| io::Error::other("failed source unlink must return an error"))?;
    let message = err.to_string().to_ascii_lowercase();
    assert!(
        message.contains("published"),
        "error must accurately report that destination was published: {err}"
    );
    assert_eq!(std::fs::read(&destination)?, payload1);
    assert!(part.exists(), "surviving hard link remains on disk");
    assert!(
        sidecar.exists(),
        "sidecar must stay intact while non-empty partial file remains"
    );

    // A subsequent download must not truncate or rewrite the completed destination via the
    // surviving hard link before publishing.
    let mut replacement = Partial::open(&destination, "peer docs:/report-v2", false).await?;
    let payload2 = b"replacement-completed";
    replacement
        .begin(ContentIdentity::new(
            u64::try_from(payload2.len()).unwrap_or(0),
            2,
        ))
        .await?;
    replacement.sink().0.write_all(b"in-progress").await?;
    replacement.flush().await?;
    assert_eq!(
        std::fs::read(&destination)?,
        payload1,
        "writing to a new partial must never mutate the published destination"
    );
    replacement.discard().await?;
    assert_eq!(
        std::fs::read(&destination)?,
        payload1,
        "discarding a subsequent partial must leave the published destination intact"
    );

    // Completing a full replacement publishes the new content cleanly.
    let mut replacement = Partial::open(&destination, "peer docs:/report-v2", false).await?;
    replacement
        .begin(ContentIdentity::new(
            u64::try_from(payload2.len()).unwrap_or(0),
            2,
        ))
        .await?;
    replacement.sink().0.write_all(payload2).await?;
    replacement.flush().await?;
    replacement.finish(true).await?;
    assert_eq!(std::fs::read(&destination)?, payload2);
    Ok(())
}

#[tokio::test]
async fn hard_link_fallback_surviving_link_cannot_be_resumed_or_truncated_when_unremovable()
-> TestResult {
    let dir = TempDir::new("persistent-unlink")?;
    let destination = dir.path().join("report");
    let part = partial_path(&destination)?;
    let sidecar = sidecar_path(&destination)?;
    let payload1 = b"completed-first-download";

    let partial = prepared_partial(&destination, payload1).await?;
    force_fallback_with_failed_part_unlink(&partial);

    let err = partial
        .finish_or_discard(false)
        .await
        .err()
        .ok_or_else(|| io::Error::other("failed source unlink must return an error"))?;
    assert!(
        err.to_string().to_ascii_lowercase().contains("published"),
        "expected published notice in error, got: {err}"
    );
    assert!(part.exists());
    assert!(sidecar.exists());
    assert_eq!(std::fs::read(&destination)?, payload1);

    // If unlinking the surviving helper link fails persistently, a later open must fail rather
    // than truncate or reuse the aliased helper inode.
    let private = dir.path().join(PRIVATE_DIRECTORY);
    std::fs::set_permissions(&private, Permissions::from_mode(0o500))?;
    let open_err = Partial::open(&destination, "peer docs:/report-v2", false)
        .await
        .err()
        .ok_or_else(|| io::Error::other("open must fail when aliased helper cannot be unlinked"))?;
    assert_eq!(open_err.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(
        std::fs::read(&destination)?,
        payload1,
        "failed open must never truncate the published destination"
    );

    // Once directory permissions allow unlinking the stale link, even resume=true must not
    // reuse the aliased inode for writing.
    std::fs::set_permissions(&private, Permissions::from_mode(0o700))?;
    let mut resumed = Partial::open(&destination, "peer docs:/report", true).await?;
    assert_eq!(resumed.offset(), 0);
    assert_eq!(resumed.identity(), None);
    resumed
        .begin(ContentIdentity::new(
            u64::try_from(payload1.len()).unwrap_or(0),
            1,
        ))
        .await?;
    resumed.sink().0.write_all(b"other-bytes").await?;
    resumed.flush().await?;
    assert_eq!(std::fs::read(&destination)?, payload1);
    resumed.discard().await?;
    assert_eq!(std::fs::read(&destination)?, payload1);
    Ok(())
}
