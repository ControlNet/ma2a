//! The supervisor process: it owns one child, its output, and its status record.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use ma2a_core::service::{Channel, LogWindow, ProcessSignal, ProcessStart, ServiceError};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use super::{
    launch::Launch,
    log::LogWriter,
    proof::Credentials,
    status::{self, SupervisorStatus},
};
use crate::process::StdinWriter;

/// How long connected daemons may keep reading after the child ended.
const LINGER: Duration = Duration::from_secs(5);
/// Bounded queue between child pipe readers and the blocking log writer.
const LOG_QUEUE_CAPACITY: usize = 8;
/// Read buffer size per child output pipe.
pub(super) const LOG_PUMP_CHUNK: usize = 32_768;

/// Pipe reader tasks paired with the dedicated blocking log writer task.
pub(super) struct LogPumps {
    readers: [JoinHandle<()>; 2],
    writer: JoinHandle<()>,
}

impl LogPumps {
    /// Waits until `deadline` for both pipes to hit EOF, aborts any remaining reader, and
    /// drains the blocking writer queue before exit synchronization.
    pub(super) async fn drain(self, deadline: tokio::time::Instant) {
        for mut reader in self.readers {
            if tokio::time::timeout_at(deadline, &mut reader)
                .await
                .is_err()
            {
                reader.abort();
                let _stopped = reader.await;
            }
        }
        // Drain every accepted chunk before `sync_log` and the final status are published.
        let _flushed = self.writer.await;
    }
}

async fn pump_stream<R: AsyncRead + Unpin>(
    sink: mpsc::Sender<(Channel, Vec<u8>)>,
    channel: Channel,
    source: Option<R>,
) {
    let Some(mut source) = source else {
        return;
    };
    let mut buffer = vec![0; LOG_PUMP_CHUNK];
    // Reserve queue capacity before reading so aborting at the drain deadline cannot drop a
    // chunk already consumed from the pipe.
    while let Ok(permit) = sink.reserve().await {
        let Ok(read) = source.read(&mut buffer).await else {
            return;
        };
        let Some(bytes) = buffer.get(..read).filter(|bytes| !bytes.is_empty()) else {
            return;
        };
        permit.send((channel, bytes.to_vec()));
    }
}

/// A request for the lifecycle task, answered once it has been carried out.
#[derive(Debug)]
pub(super) enum Lifecycle {
    Go(oneshot::Sender<SupervisorStatus>),
    Abort(oneshot::Sender<Result<SupervisorStatus, ServiceError>>),
    Signal(ProcessSignal, oneshot::Sender<Result<(), ServiceError>>),
    Terminate(u32, oneshot::Sender<SupervisorStatus>),
}

/// State every connection and the lifecycle task share.
#[derive(Debug)]
pub(super) struct Shared {
    pub(super) credentials: Credentials,
    pub(super) directory: PathBuf,
    pub(super) start: ProcessStart,
    pub(super) status: watch::Sender<SupervisorStatus>,
    pub(super) log: Arc<Mutex<LogWriter>>,
    pub(super) output: watch::Sender<LogWindow>,
    pub(super) stdin: tokio::sync::Mutex<Option<StdinWriter>>,
    pub(super) writer: AtomicBool,
    pub(super) requests: mpsc::Sender<Lifecycle>,
    pub(super) connections: AtomicUsize,
}

impl Shared {
    /// Returns the output directory.
    pub(super) fn log_directory(&self) -> PathBuf {
        log_directory(&self.directory)
    }

    pub(super) fn incomplete_log(&self) -> Option<status::IncompleteLog> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .incomplete()
    }

    /// Records a status durably, then publishes it.
    ///
    /// The write and its syncs run on the blocking pool so a slow disk never stalls the
    /// connections that prove ownership to a daemon.
    pub(super) async fn record(&self, next: SupervisorStatus) {
        let directory = self.directory.clone();
        let incomplete = matches!(next, SupervisorStatus::Ended(..))
            .then(|| self.incomplete_log())
            .flatten();
        // A status that cannot be written stays without durable evidence; watchers still
        // learn it so a live daemon is never misled.
        let _written =
            tokio::task::spawn_blocking(move || status::write_record(&directory, next, incomplete))
                .await;
        self.status.send_replace(next);
    }

    fn publish_window(&self, window: LogWindow) {
        self.output.send_if_modified(|current| {
            if *current == window {
                false
            } else {
                *current = window;
                true
            }
        });
    }

    /// Makes all appended output durable and finalizes any trailing retention gap, on the
    /// blocking pool.
    pub(super) async fn sync_log(self: &Arc<Self>) {
        let shared = Arc::clone(self);
        let _finished = tokio::task::spawn_blocking(move || {
            let mut log = shared.log.lock().unwrap_or_else(PoisonError::into_inner);
            shared.publish_window(log.finish_or_mark_incomplete());
        })
        .await;
    }

    /// Waits for any in-flight log mutation to publish, then returns the watch window.
    pub(super) async fn published_window(&self) -> Result<LogWindow, ServiceError> {
        let log = Arc::clone(&self.log);
        let output = self.output.subscribe();
        tokio::task::spawn_blocking(move || {
            let _guard = log.lock().unwrap_or_else(PoisonError::into_inner);
            *output.borrow()
        })
        .await
        .map_err(|_| ServiceError::Internal)
    }

    /// Spawns async pipe readers feeding a dedicated blocking log writer over a bounded queue.
    ///
    /// Moving writes and segment rotations off Tokio workers prevents slow disks or `sync_all`
    /// from stalling async timers and IPC handling while preserving chunk order and backpressure.
    pub(super) fn log_pumps<R1, R2>(
        self: &Arc<Self>,
        stdout: Option<R1>,
        stderr: Option<R2>,
    ) -> LogPumps
    where
        R1: AsyncRead + Send + Unpin + 'static,
        R2: AsyncRead + Send + Unpin + 'static,
    {
        let (sink, mut receiver) = mpsc::channel::<(Channel, Vec<u8>)>(LOG_QUEUE_CAPACITY);
        let shared = Arc::clone(self);
        let writer = tokio::task::spawn_blocking(move || {
            while let Some((channel, bytes)) = receiver.blocking_recv() {
                shared.append(channel, &bytes);
            }
        });
        let readers = [
            tokio::spawn(pump_stream(sink.clone(), Channel::Output, stdout)),
            tokio::spawn(pump_stream(sink, Channel::Error, stderr)),
        ];
        LogPumps { readers, writer }
    }

    /// Appends one output chunk and publishes the new window.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "window publication must stay ordered with the write lock"
    )]
    pub(super) fn append(&self, channel: ma2a_core::service::Channel, bytes: &[u8]) {
        let mut log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        let appended = log.append(channel, bytes);
        let window = log.window();
        #[cfg(test)]
        run_before_publish(self);
        if appended.is_ok() {
            self.publish_window(window);
        } else {
            // Keep `first_available` current when retention reclaimed an old segment before the
            // write failed, bounded by `current.end` and monotonic so readers never see
            // `first_available > end` or a backward window.
            self.output.send_if_modified(|current| {
                let next_first = window
                    .first_available
                    .min(current.end)
                    .max(current.first_available);
                if current.first_available == next_first {
                    false
                } else {
                    current.first_available = next_first;
                    true
                }
            });
        }
    }

    /// Takes the single stdin writer lease.
    pub(super) fn lease(&self) -> bool {
        self.writer
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Releases the stdin writer lease.
    pub(super) fn release(&self) {
        self.writer.store(false, Ordering::Release);
    }
}

/// Returns the output directory inside a Process directory.
pub fn log_directory(directory: &Path) -> PathBuf {
    directory.join("log")
}

/// Detaches this supervisor from the daemon's session and terminal (Unix).
///
/// # Errors
/// Returns an I/O error when a new session cannot be created.
#[cfg_attr(
    windows,
    expect(clippy::missing_const_for_fn, reason = "Unix creates a session here")
)]
pub fn detach_session() -> io::Result<()> {
    #[cfg(unix)]
    rustix::process::setsid().map_err(io::Error::from)?;
    Ok(())
}

/// Runs one supervisor until its child ended and connected daemons finished reading.
///
/// # Errors
/// Returns an I/O error when the Process directory, output, or socket cannot be created.
pub async fn supervise(launch: Launch) -> io::Result<()> {
    std::fs::create_dir_all(&launch.directory)?;
    // No status record is written yet: its absence means no child was spawned, exactly as
    // `awaiting` would, and the socket becomes reachable without waiting for a disk sync.
    let limit = u64::from(launch.start.log_limit());
    let log = LogWriter::create(&log_directory(&launch.directory), limit)?;
    let listener = launch.address.bind()?;
    let (requests, receiver) = mpsc::channel(16);
    let window = log.window();
    let shared = Arc::new(Shared {
        credentials: launch.credentials,
        directory: launch.directory,
        start: launch.start,
        status: watch::Sender::new(SupervisorStatus::Awaiting),
        log: Arc::new(Mutex::new(log)),
        output: watch::Sender::new(window),
        stdin: tokio::sync::Mutex::new(None),
        writer: AtomicBool::new(false),
        requests,
        connections: AtomicUsize::new(0),
    });
    let stop = CancellationToken::new();
    let serving = tokio::spawn(super::host_serve::serve(
        listener,
        Arc::clone(&shared),
        stop.clone(),
    ));
    super::host_child::lifecycle(Arc::clone(&shared), receiver).await;
    let deadline = tokio::time::Instant::now() + LINGER;
    while shared.connections.load(Ordering::Acquire) > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    stop.cancel();
    let _served = serving.await;
    #[cfg(unix)]
    let _removed = std::fs::remove_file(launch.address.as_str());
    Ok(())
}

#[cfg(test)]
type BeforePublish = Box<dyn FnOnce(&Shared)>;

#[cfg(test)]
thread_local! {
    static BEFORE_PUBLISH: std::cell::RefCell<Option<BeforePublish>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn set_before_publish(hook: BeforePublish) {
    BEFORE_PUBLISH.with(|slot| *slot.borrow_mut() = Some(hook));
}

#[cfg(test)]
fn run_before_publish(shared: &Shared) {
    let hook = BEFORE_PUBLISH.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook(shared);
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
