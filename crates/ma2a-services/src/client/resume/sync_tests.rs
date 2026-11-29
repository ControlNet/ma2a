use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use ma2a_core::service::{
    Channel, ContentIdentity, FrameKind, ServiceError, TransferAccept, TransferResult,
};

use super::{Partial, partial_path};
use crate::{
    FrameReader, FrameWriter,
    client::{ClientError, transfer},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> std::io::Result<Self> {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ma2a-resume-{label}-{}-{id}", std::process::id()));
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

async fn scripted_stream(content: &[u8]) -> Result<Vec<u8>, ServiceError> {
    let mut bytes = Vec::new();
    let identity = ContentIdentity::new(u64::try_from(content.len()).unwrap_or(0), 1);
    let mut writer = FrameWriter::new(&mut bytes);
    let accept = TransferAccept::Get(identity)
        .encode()
        .map_err(|_| ServiceError::Internal)?;
    writer.frame(FrameKind::Accept, &accept).await?;
    writer.data(Channel::Output, content).await?;
    let hash = *blake3::hash(content).as_bytes();
    let result = TransferResult::new(identity.size(), identity.size(), hash);
    let outcome =
        TransferResult::encode_outcome(&Ok(result)).map_err(|_| ServiceError::Internal)?;
    writer.frame(FrameKind::Outcome, &outcome).await?;
    writer.flush().await?;
    Ok(bytes)
}

async fn drive_download(
    partial: &mut Partial,
    stream: &[u8],
) -> Result<TransferResult, ClientError> {
    let mut reader = FrameReader::new(stream);
    let identity = transfer::download_accepted(&mut reader).await?;
    partial.begin(identity).await?;
    let offset = partial.offset();
    transfer::download_content(&mut reader, partial.sink(), (identity, offset)).await
}

#[tokio::test]
async fn directory_sync_error_prevents_first_content_write() -> TestResult {
    let payload = b"body-must-not-be-written";
    let stream = scripted_stream(payload).await?;

    for fail_parent in [false, true] {
        let label = if fail_parent { "parent" } else { "helper" };
        let dir = TempDir::new(label)?;
        let destination = dir.path().join("report");
        let mut partial = Partial::open(&destination, "peer docs:/report", false).await?;
        partial.with_helpers_mut(|helpers| {
            if fail_parent {
                helpers.parent.0.set_fail_sync();
            } else {
                helpers.directory.set_fail_sync();
            }
        });

        let result = drive_download(&mut partial, &stream).await;
        assert!(
            result.is_err(),
            "{label} directory sync error must fail before writing content"
        );
        assert_eq!(partial.identity(), None, "{label}");
        assert_eq!(
            std::fs::metadata(partial_path(&destination)?)?.len(),
            0,
            "{label}: partial file must remain empty when directory sync fails"
        );
        partial.discard().await?;
    }
    Ok(())
}

#[tokio::test]
async fn fresh_destination_downloads_with_directory_syncs() -> TestResult {
    let dir = TempDir::new("fresh-sync")?;
    let destination = dir.path().join("report");
    let payload = b"durable-sidecar-before-body";
    let stream = scripted_stream(payload).await?;

    let mut partial = Partial::open(&destination, "peer docs:/report", false).await?;
    let result = drive_download(&mut partial, &stream).await?;
    assert_eq!(result.bytes, u64::try_from(payload.len()).unwrap_or(0));
    partial.finish(false).await?;
    assert_eq!(std::fs::read(&destination)?, payload);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn begin_directory_sync_does_not_block_single_worker_runtime() -> TestResult {
    for block_parent in [false, true] {
        let label = if block_parent { "parent" } else { "helper" };
        let dir = TempDir::new(&format!("begin-worker-{label}"))?;
        let destination = dir.path().join("report");
        let mut partial = Partial::open(&destination, "peer docs:/report", false).await?;

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let (wake_tx, wake_rx) = tokio::sync::oneshot::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let order = Arc::new(Mutex::new(Vec::new()));

        let helper_order = Arc::clone(&order);
        let helper_entered = entered_tx.clone();
        let helper_release = Arc::clone(&release_rx);
        let parent_order = Arc::clone(&order);
        partial.with_helpers_mut(|helpers| {
            helpers.directory.set_sync_hook(move || {
                helper_order
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("helper");
                if !block_parent {
                    let _sent = helper_entered.send(());
                    let _released = helper_release
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .recv();
                }
                Ok(())
            });
            helpers.parent.0.set_sync_hook(move || {
                parent_order
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("parent");
                if block_parent {
                    let _sent = entered_tx.send(());
                    let _released = release_rx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .recv();
                }
                Ok(())
            });
        });

        let probe_dest = destination.clone();
        let watchdog = std::thread::spawn(move || {
            entered_rx.recv().map_err(|_| "sync hook never ran")?;
            let lease_held = Partial::open_blocking(
                &probe_dest,
                ("peer docs:/other".to_owned(), false),
                &|| Ok(None),
            )
            .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock);
            let _woke = wake_tx.send(());
            let progressed = done_rx.recv_timeout(Duration::from_secs(2)).is_ok();
            let _released = release_tx.send(());
            Ok::<(bool, bool), &'static str>((progressed, lease_held))
        });

        let unrelated = tokio::spawn(async move {
            if wake_rx.await.is_ok() {
                let _sent = done_tx.send(());
            }
        });

        partial.begin(ContentIdentity::new(10, 1)).await?;
        let (progressed, lease_held) = watchdog
            .join()
            .map_err(|_| io::Error::other("watchdog panicked"))??;
        let _joined = unrelated.await;

        assert!(
            progressed,
            "{label}: unrelated task must make progress on single-worker runtime while directory sync blocks"
        );
        assert!(
            lease_held,
            "{label}: destination lease must stay held while directory sync blocks"
        );
        assert_eq!(
            *order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec!["helper", "parent"],
            "{label}: sync order must be helper directory before parent directory"
        );
        partial.discard().await?;
    }
    Ok(())
}
