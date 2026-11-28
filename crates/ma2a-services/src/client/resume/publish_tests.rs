use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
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
            std::env::temp_dir().join(format!("ma2a-publish-{label}-{}-{id}", std::process::id()));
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

struct OrderSync<'a> {
    order: &'a Arc<Mutex<Vec<&'static str>>>,
    event_tx: &'a mpsc::Sender<&'static str>,
    release_rx: Mutex<mpsc::Receiver<()>>,
}

fn install_order_sync_hooks(
    partial: &Partial,
    (destination, part, sidecar, payload): (&Path, &Path, &Path, &'static [u8]),
    sync: OrderSync<'_>,
) {
    let OrderSync {
        order,
        event_tx,
        release_rx,
    } = sync;
    let parent_dest = destination.to_path_buf();
    let parent_sidecar = sidecar.to_path_buf();
    let parent_order = Arc::clone(order);
    let parent_event = event_tx.clone();
    let helper_part = part.to_path_buf();
    let helper_sidecar = sidecar.to_path_buf();
    let helper_order = Arc::clone(order);
    let helper_syncs = AtomicUsize::new(0);
    partial.with_helpers_mut(|helpers| {
        helpers.parent.0.set_sync_hook(move || {
            assert_eq!(
                std::fs::read(&parent_dest)?,
                payload,
                "final rename must happen before parent directory sync"
            );
            assert!(
                parent_sidecar.exists(),
                "sidecar must stay intact until parent directory sync completes"
            );
            parent_order
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("parent");
            let _sent = parent_event.send("sync_entered");
            let _released = release_rx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .recv();
            Ok(())
        });
        helpers.directory.set_sync_hook(move || {
            let sync_index = helper_syncs.fetch_add(1, Ordering::SeqCst);
            if sync_index == 0 {
                assert!(
                    !helper_part.exists(),
                    "partial file must be gone before first helper directory sync"
                );
                assert!(
                    helper_sidecar.exists(),
                    "sidecar must stay intact until first helper directory sync completes"
                );
                helper_order
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push("helper_pre_sidecar");
            } else {
                assert!(
                    !helper_sidecar.exists(),
                    "sidecar must be removed before second helper directory sync"
                );
                helper_order
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push("helper_post_sidecar");
            }
            Ok(())
        });
    });
}

#[tokio::test(flavor = "current_thread")]
async fn finish_syncs_destination_and_source_directories_after_rename_before_success() -> TestResult
{
    let dir = TempDir::new("order")?;
    let destination = dir.path().join("report");
    let part = partial_path(&destination)?;
    let sidecar = sidecar_path(&destination)?;
    let payload = b"published-and-synced";
    let partial = prepared_partial(&destination, payload).await?;

    let (event_tx, event_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (wake_tx, wake_rx) = tokio::sync::oneshot::channel();
    let (checked_tx, checked_rx) = mpsc::channel();
    let order = Arc::new(Mutex::new(Vec::new()));
    let finished_flag = Arc::new(AtomicBool::new(false));
    install_order_sync_hooks(
        &partial,
        (&destination, &part, &sidecar, payload),
        OrderSync {
            order: &order,
            event_tx: &event_tx,
            release_rx: Mutex::new(release_rx),
        },
    );

    let done_in_task = Arc::clone(&finished_flag);
    let finish_task = tokio::spawn(async move {
        let result = partial.finish(false).await;
        done_in_task.store(true, Ordering::SeqCst);
        let _sent = event_tx.send("finish_returned");
        result
    });

    let done_in_probe = Arc::clone(&finished_flag);
    let probe = tokio::spawn(async move {
        if wake_rx.await.is_ok() {
            let premature = done_in_probe.load(Ordering::SeqCst);
            let _sent = checked_tx.send(premature);
        }
    });

    let watchdog = std::thread::spawn(move || {
        let first = event_rx.recv().ok();
        let entered = first == Some("sync_entered");
        let _woke = wake_tx.send(());
        let premature = if entered {
            checked_rx.recv().unwrap_or(true)
        } else {
            true
        };
        let _released = release_tx.send(());
        (entered, premature)
    });

    finish_task.await??;
    let (entered, premature) = watchdog
        .join()
        .map_err(|_| io::Error::other("watchdog panicked"))?;
    let _joined = probe.await;

    assert!(
        entered,
        "parent directory sync must run after final rename before finish returns"
    );
    assert!(
        !premature,
        "caller must not receive success while post-publish directory sync is blocked"
    );
    assert_eq!(
        *order.lock().unwrap_or_else(PoisonError::into_inner),
        vec!["parent", "helper_pre_sidecar", "helper_post_sidecar"]
    );
    assert_eq!(std::fs::read(&destination)?, payload);
    Ok(())
}

#[tokio::test]
async fn post_publish_directory_sync_failure_reports_uncertain_durability() -> TestResult {
    let payload = b"published-sync-failed";

    for (fail_parent, discard_on_error) in
        [(true, false), (true, true), (false, false), (false, true)]
    {
        let label = format!(
            "{}-{}",
            if fail_parent { "parent" } else { "helper" },
            if discard_on_error { "discard" } else { "keep" }
        );
        let dir = TempDir::new(&label)?;
        let destination = dir.path().join("report");
        let sidecar = sidecar_path(&destination)?;
        let partial = prepared_partial(&destination, payload).await?;
        partial.with_helpers_mut(|helpers| {
            if fail_parent {
                helpers.parent.0.set_fail_sync();
            } else {
                helpers.directory.set_fail_sync();
            }
        });

        let result = if discard_on_error {
            partial.finish_or_discard(false).await
        } else {
            partial.finish(false).await
        };
        let error = result
            .err()
            .ok_or_else(|| io::Error::other(format!("{label}: sync failure must fail publish")))?;
        let message = error.to_string().to_ascii_lowercase();
        assert!(
            message.contains("published") && message.contains("uncertain"),
            "{label}: expected uncertain durability message, got: {error}"
        );
        assert_eq!(
            std::fs::read(&destination)?,
            payload,
            "{label}: published file must be present"
        );
        assert!(
            sidecar.exists(),
            "{label}: sidecar must stay intact when {label} directory sync fails before sidecar removal"
        );
        // The destination lease must have been released so a later download is not blocked.
        let reopened = Partial::open(&destination, "peer docs:/report", false).await?;
        reopened.discard().await?;
    }
    Ok(())
}
