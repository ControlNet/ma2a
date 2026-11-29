//! The lifecycle of one supervised child: two-phase start, output, signals, and its end.

use std::{process::Stdio, sync::Arc, time::Duration};

use ma2a_core::service::{ProcessSignal, ServiceError, Termination};
use tokio::sync::{mpsc, oneshot};

use super::{
    host::{Lifecycle, LogPumps, Shared},
    status::{EndCause, SupervisorStatus},
};
use crate::process::{self, Spawned};

/// Without `go` in this time the supervisor exits and no child ever exists.
pub const GO_DEADLINE: Duration = Duration::from_secs(30);
/// Bound on draining output left in the pipes after the child ended.
const DRAIN: Duration = Duration::from_secs(5);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
tokio::task_local! {
    static TERMINATION_WAITERS: Arc<std::sync::atomic::AtomicUsize>;
}

/// Runs the lifecycle to its final status.
pub(super) async fn lifecycle(shared: Arc<Shared>, mut requests: mpsc::Receiver<Lifecycle>) {
    if let Some(go) = await_go(&shared, &mut requests).await {
        let running = spawn(&shared).await;
        let _sent = go.send(*shared.status.borrow());
        if let Some(running) = running {
            run(&shared, running, &mut requests).await;
        }
    }
    // Connections keep a sender while the supervisor lingers. Dropping the receiver drains it
    // only once, so a request sent between `reserve` and `send` would wait for a reply until
    // the linger ends; closing first and draining until no slot is reserved drops it, and its
    // connection answers from the final status.
    requests.close();
    while requests.recv().await.is_some() {}
}

/// Waits for `go`; every other request is answered as if no child exists yet.
async fn await_go(
    shared: &Shared,
    requests: &mut mpsc::Receiver<Lifecycle>,
) -> Option<oneshot::Sender<SupervisorStatus>> {
    let deadline = tokio::time::sleep(GO_DEADLINE);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline => break,
            request = requests.recv() => match request {
                // The reply follows the spawn, once the status is known.
                Some(Lifecycle::Go(reply)) => return Some(reply),
                Some(Lifecycle::Abort(reply)) => {
                    shared.record(SupervisorStatus::NeverStarted(now_ms())).await;
                    let _sent = reply.send(Ok(*shared.status.borrow()));
                    return None;
                }
                Some(Lifecycle::Signal(_, reply)) => {
                    let _sent = reply.send(Err(ServiceError::NotRunning));
                }
                Some(Lifecycle::Terminate(_, reply)) => {
                    shared.record(SupervisorStatus::NeverStarted(now_ms())).await;
                    let _sent = reply.send(*shared.status.borrow());
                    return None;
                }
                None => break,
            },
        }
    }
    shared
        .record(SupervisorStatus::NeverStarted(now_ms()))
        .await;
    None
}

async fn spawn(shared: &Arc<Shared>) -> Option<(Spawned, LogPumps)> {
    let spec = shared.start.spec();
    let command = spec
        .program()
        .ok_or(ServiceError::SpawnFailed)
        .and_then(|program| process::command(program, spec));
    let Ok(mut command) = command else {
        shared.record(SupervisorStatus::SpawnFailed(now_ms())).await;
        return None;
    };
    command.stdin(if shared.start.stdin() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    #[cfg(windows)]
    let (stdout, stderr) = {
        let Ok((out_read, out_write)) = pipe_windows::output_pipe().await else {
            shared.record(SupervisorStatus::SpawnFailed(now_ms())).await;
            return None;
        };
        let Ok((err_read, err_write)) = pipe_windows::output_pipe().await else {
            shared.record(SupervisorStatus::SpawnFailed(now_ms())).await;
            return None;
        };
        command.stdout(out_write).stderr(err_write);
        (Some(out_read), Some(err_read))
    };
    #[cfg(not(windows))]
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let Ok(mut child) = command.spawn() else {
        shared.record(SupervisorStatus::SpawnFailed(now_ms())).await;
        return None;
    };
    drop(command);
    #[cfg(not(windows))]
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    if let Some(stdin) = child.stdin.take()
        && let Ok(mut slot) = shared.stdin.try_lock()
    {
        *slot = Some(stdin);
    }
    let pid = child.id().unwrap_or(0);
    shared
        .record(SupervisorStatus::Running(pid, now_ms()))
        .await;
    let pumps = shared.log_pumps(stdout, stderr);
    Some((Spawned::new(child), pumps))
}

/// Serves requests while the child runs, then records how it ended.
async fn run(
    shared: &Arc<Shared>,
    (mut spawned, pumps): (Spawned, LogPumps),
    requests: &mut mpsc::Receiver<Lifecycle>,
) {
    let mut terminating: Option<(tokio::time::Instant, Vec<oneshot::Sender<SupervisorStatus>>)> =
        None;
    // The grace period ends in one kill; a child that outlives it is waited for, not killed
    // again on every turn of this loop.
    let mut killed = false;
    let status = loop {
        let kill_at = terminating.as_ref().map(|(at, _)| *at).filter(|_| !killed);
        tokio::select! {
            status = spawned.child.wait() => break status.ok(),
            () = sleep_until(kill_at) => {
                spawned.kill_all();
                killed = true;
            }
            request = requests.recv() => match request {
                Some(Lifecycle::Go(reply)) => {
                    let _sent = reply.send(*shared.status.borrow());
                }
                Some(Lifecycle::Abort(reply)) => {
                    let _sent = reply.send(Err(ServiceError::ProcessActive));
                }
                Some(Lifecycle::Signal(signal, reply)) => {
                    let _sent = reply.send(signal_group(&mut spawned, signal));
                }
                Some(Lifecycle::Terminate(grace_ms, reply)) => {
                    let requested = tokio::time::Instant::now()
                        + Duration::from_millis(u64::from(grace_ms));
                    let (deadline, waiters) = terminating.get_or_insert_with(|| {
                        let _signalled = signal_group(&mut spawned, ProcessSignal::Terminate);
                        (requested, Vec::new())
                    });
                    // A later, stricter termination (for example an operator kill or revoked
                    // authorization) can always shorten an existing grace deadline.
                    if requested < *deadline {
                        *deadline = requested;
                    }
                    waiters.retain(|waiter| !waiter.is_closed());
                    if !reply.is_closed() {
                        waiters.push(reply);
                    }
                    #[cfg(test)]
                    let _ = TERMINATION_WAITERS.try_with(|count| {
                        count.store(waiters.len(), std::sync::atomic::Ordering::Release);
                    });
                }
                None => {}
            },
        }
    };
    // Anything the child left in its process group ends with it.
    spawned.kill_all();
    // Both pipes share one drain; a pump still reading after it (a process outside the group
    // holds the pipe) is stopped, so nothing is logged after the final status.
    pumps.drain(tokio::time::Instant::now() + DRAIN).await;
    shared.sync_log().await;
    #[cfg(debug_assertions)]
    if std::env::var_os("MA2A_TEST_SUPERVISOR_FAULT").is_some_and(|point| point == "before_status")
    {
        super::crash();
    }
    let termination = status.map_or(Termination::Unknown, process::termination);
    let cause = if terminating.is_some() {
        EndCause::Terminated
    } else {
        EndCause::Exited
    };
    shared
        .record(SupervisorStatus::Ended(termination, cause, now_ms()))
        .await;
    for waiter in terminating.map(|(_, waiters)| waiters).unwrap_or_default() {
        let _sent = waiter.send(*shared.status.borrow());
    }
}

async fn sleep_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Sends one signal to the child's process group; Windows can only end the child.
#[cfg_attr(
    unix,
    expect(
        clippy::needless_pass_by_ref_mut,
        reason = "Windows ends the child through it"
    )
)]
fn signal_group(spawned: &mut Spawned, signal: ProcessSignal) -> Result<(), ServiceError> {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process_group};
        let raw = match signal {
            ProcessSignal::Interrupt => Signal::INT,
            ProcessSignal::Terminate => Signal::TERM,
            ProcessSignal::Kill => Signal::KILL,
            ProcessSignal::Hangup => Signal::HUP,
            ProcessSignal::Quit => Signal::QUIT,
            ProcessSignal::User1 => Signal::USR1,
            ProcessSignal::User2 => Signal::USR2,
        };
        let group = spawned
            .group()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .ok_or(ServiceError::NotRunning)?;
        kill_process_group(group, raw).map_err(|_| ServiceError::NotRunning)
    }
    #[cfg(windows)]
    match signal {
        ProcessSignal::Terminate | ProcessSignal::Kill => {
            spawned.kill_all();
            Ok(())
        }
        _ => Err(ServiceError::InvalidInput),
    }
}

#[cfg(test)]
#[path = "host_child_drain_tests.rs"]
mod drain_tests;
#[cfg(test)]
#[path = "host_child_incomplete_tests.rs"]
mod incomplete_tests;
#[cfg(all(test, unix))]
#[path = "host_child_log_tests.rs"]
mod log_tests;
#[cfg(windows)]
#[path = "host_child_pipe_windows.rs"]
mod pipe_windows;
#[cfg(test)]
#[path = "host_child_pump_tests.rs"]
mod pump_tests;
#[cfg(test)]
#[path = "host_child_tests.rs"]
mod tests;
