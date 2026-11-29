//! Process stdin on Windows, where a write to a child's pipe finishes on another thread.
#![cfg(windows)]

#[path = "support/host.rs"]
mod support;

use std::{
    process::Command,
    sync::mpsc as std_mpsc,
    time::{Duration, Instant},
};

use ma2a_core::service::{
    Channel as DataChannel, EndReason, ExecRequest, FrameKind, LogFrom, ProcessId, ProcessResult,
    ProcessSpec, ProcessStart, ServiceError, Termination,
};
use ma2a_services::{
    OperationEnd, serve_exec,
    supervisor::{
        Channel, Credentials, EndCause, GO_DEADLINE, Launch, SupervisorAddress, SupervisorRequest,
        SupervisorStatus, launch::ready, log, log_directory, status, supervise,
    },
};
use support::{TempRoot, TestResult, drain, pipe_with};
use tokio_util::sync::CancellationToken;

/// A supervisor of `program args` with stdin, in a fresh directory.
fn supervised(
    root: &TempRoot,
    (program, args): (&str, &[&str]),
) -> TestResult<(Launch, tokio::task::JoinHandle<std::io::Result<()>>)> {
    let spec = ProcessSpec::new(
        Some(program.to_owned()),
        args.iter().map(|arg| (*arg).to_owned()).collect(),
        None,
    )?;
    let mut secret = [0; 32];
    getrandom::fill(&mut secret)?;
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)?;
    let launch = Launch {
        credentials: Credentials::new(ProcessId::random()?, secret),
        directory: root.path().join("process"),
        address: SupervisorAddress::new(format!("ma2a-test-{:016x}", u64::from_le_bytes(nonce))),
        start: ProcessStart::new(spec, true, 1_048_576)?,
    };
    let task = tokio::spawn(supervise(launch.clone()));
    Ok((launch, task))
}

async fn open(launch: &Launch, request: SupervisorRequest) -> TestResult<Channel> {
    let (reader, mut writer) = ready(&launch.address, &launch.credentials).await?;
    writer.frame(FrameKind::Open, &request.to_bytes()).await?;
    Ok((reader, writer))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdin_the_child_closed_is_refused_not_reported_written() -> TestResult {
    // Given: a child that closes its stdin, says so, and keeps running.
    let close = "$k = Add-Type -Name K -PassThru -MemberDefinition '\
        [DllImport(\"kernel32.dll\")] public static extern System.IntPtr GetStdHandle(int n); \
        [DllImport(\"kernel32.dll\")] public static extern bool CloseHandle(System.IntPtr h);'; \
        [void]$k::CloseHandle($k::GetStdHandle(-10)); \
        [Console]::Out.WriteLine('closed'); [Console]::Out.Flush(); Start-Sleep 60";
    let root = TempRoot::new("win-stdin-closed")?;
    let (launch, task) = supervised(&root, ("powershell", &["-NoProfile", "-Command", close]))?;
    let (mut go, _go) = open(&launch, SupervisorRequest::Go).await?;
    assert_eq!(go.expect().await?.kind(), FrameKind::Outcome);
    let (mut output, _output) =
        open(&launch, SupervisorRequest::Attach(LogFrom::Start, false)).await?;
    assert_eq!(output.expect().await?.kind(), FrameKind::Accept);
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains("closed") {
            let frame = output.expect().await?;
            seen.extend_from_slice(frame.data()?.1);
        }
        TestResult::Ok(())
    })
    .await??;

    // When
    let (mut reader, mut writer) = open(&launch, SupervisorRequest::Stdin(false)).await?;
    assert_eq!(reader.expect().await?.kind(), FrameKind::Accept);
    writer.data(DataChannel::Input, b"hello").await?;
    writer.end(DataChannel::Input).await?;
    writer.flush().await?;

    // Then: the write fails rather than counting input that never reached the child.
    let answer = tokio::time::timeout(Duration::from_secs(5), reader.expect()).await??;
    assert_eq!(
        answer.rejection().ok(),
        Some(ServiceError::StdinClosed),
        "{answer:?}"
    );
    drop((output, reader, writer));
    let (mut ended, _ended) = open(&launch, SupervisorRequest::Terminate(0)).await?;
    assert_eq!(ended.expect().await?.kind(), FrameKind::Outcome);
    tokio::time::timeout(GO_DEADLINE + Duration::from_secs(20), task).await???;
    Ok(())
}

struct KillPidOnDrop(Option<u32>);

impl Drop for KillPidOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            let _killed = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .output();
        }
    }
}

fn process_alive(pid: u32) -> TestResult<bool> {
    let status = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            &format!(
                "exit ([int](-not [bool](Get-Process -Id {pid} -ErrorAction SilentlyContinue)))"
            ),
        ])
        .status()?;
    Ok(status.success())
}

fn parse_descendant_pid(bytes: &[u8]) -> Option<u32> {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .find_map(|line| line.trim().strip_prefix("DESC="))
        .and_then(|pid| pid.parse().ok())
}

async fn attach_until_ended(launch: &Launch) -> TestResult<(u32, SupervisorStatus)> {
    let (mut go, go_writer) = open(launch, SupervisorRequest::Go).await?;
    assert_eq!(go.expect().await?.kind(), FrameKind::Outcome);
    drop((go, go_writer));
    let (mut attach, attach_writer) =
        open(launch, SupervisorRequest::Attach(LogFrom::Start, false)).await?;
    assert_eq!(attach.expect().await?.kind(), FrameKind::Accept);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let final_status = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let frame = attach.expect().await?;
            match frame.kind() {
                FrameKind::Data => match frame.data()? {
                    (DataChannel::Output, bytes) => stdout.extend_from_slice(bytes),
                    (DataChannel::Error, bytes) => stderr.extend_from_slice(bytes),
                    _ => {}
                },
                FrameKind::Outcome => {
                    return TestResult::Ok(SupervisorStatus::from_bytes(frame.payload())?);
                }
                _ => {}
            }
        }
    })
    .await??;
    drop((attach, attach_writer));
    let pid = parse_descendant_pid(&stdout)
        .ok_or_else(|| format!("missing descendant pid in stdout: {stdout:?}"))?;
    assert!(
        String::from_utf8_lossy(&stderr).contains("err-before-exit"),
        "missing stderr output: {stderr:?}"
    );
    Ok((pid, final_status))
}

#[test]
fn supervisor_exits_within_drain_and_linger_while_descendant_holds_output_pipes() -> TestResult {
    // Given: a short-lived child that starts an idle background descendant inheriting stdout and
    // stderr, writes to both, and exits 0.
    let script = "$psi = New-Object System.Diagnostics.ProcessStartInfo; \
        $psi.FileName = 'powershell.exe'; \
        $psi.Arguments = '-NoProfile -Command Start-Sleep 60'; \
        $psi.UseShellExecute = $false; \
        $p = [System.Diagnostics.Process]::Start($psi); \
        [Console]::Out.WriteLine(\"DESC=$($p.Id)\"); [Console]::Out.Flush(); \
        [Console]::Error.WriteLine('err-before-exit'); [Console]::Error.Flush()";
    let root = TempRoot::new("win-descendant-pipes")?;
    let spec = ProcessSpec::new(
        Some("powershell".to_owned()),
        vec![
            "-NoProfile".to_owned(),
            "-Command".to_owned(),
            script.to_owned(),
        ],
        None,
    )?;
    let mut secret = [0; 32];
    getrandom::fill(&mut secret)?;
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)?;
    let launch = Launch {
        credentials: Credentials::new(ProcessId::random()?, secret),
        directory: root.path().join("process"),
        address: SupervisorAddress::new(format!("ma2a-test-{:016x}", u64::from_le_bytes(nonce))),
        start: ProcessStart::new(spec, false, 1_048_576)?,
    };

    // Run supervise inside its own Tokio runtime on a dedicated thread, mirroring the real
    // `ma2a __process-supervisor` process whose runtime Drop waits for blocking-pool tasks.
    let supervisor_launch = launch.clone();
    let (done_tx, done_rx) = std_mpsc::channel::<std::io::Result<()>>();
    let supervisor_thread = std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .and_then(|runtime| {
                let outcome = runtime.block_on(supervise(supervisor_launch));
                drop(runtime);
                outcome
            });
        let _sent = done_tx.send(result);
    });

    // When: the daemon starts the child, reads the descendant PID, and disconnects once the
    // child's terminal status is reported.
    let client_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut guard = KillPidOnDrop(None);
    let (descendant_pid, recorded_after_attach) =
        client_rt.block_on(attach_until_ended(&launch))?;
    guard.0 = Some(descendant_pid);
    drop(client_rt);

    // Then: terminal status was recorded and the supervisor runtime shuts down within the drain
    // and linger bounds while the idle descendant is still alive.
    assert!(
        matches!(
            recorded_after_attach,
            SupervisorStatus::Ended(Termination::Exited(0), EndCause::Exited, _)
        ),
        "unexpected final status: {recorded_after_attach:?}"
    );
    assert_eq!(
        status::read(&launch.directory)?,
        Some(recorded_after_attach)
    );
    let shutdown_start = Instant::now();
    let shutdown_result = done_rx.recv_timeout(Duration::from_secs(15)).map_err(|_| {
        format!(
            "supervisor runtime hung for {:?} while descendant {descendant_pid} held output pipes",
            shutdown_start.elapsed()
        )
    })?;
    shutdown_result?;
    assert!(
        process_alive(descendant_pid)?,
        "descendant {descendant_pid} should still be alive when supervisor exits"
    );
    let logged = log::read(&log_directory(&launch.directory), 0, 4_096)?;
    assert!(!logged.records.is_empty());
    drop(guard);
    supervisor_thread
        .join()
        .map_err(|_| "supervisor thread panicked")?;
    Ok(())
}

async fn run_exec_and_probe_blocking_pool(
    request: ExecRequest,
    pid_tx: std_mpsc::Sender<u32>,
) -> TestResult {
    let ((mut client_reader, _client_writer), (mut server_reader, mut server_writer)) =
        pipe_with(1 << 20);
    let shutdown = CancellationToken::new();
    let (report, frames) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(
            serve_exec(request, &shutdown, (&mut server_reader, &mut server_writer)),
            drain(&mut client_reader)
        )
    })
    .await?;
    let frames = frames?;
    assert_eq!(report.end, OperationEnd::Completed);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    for frame in frames
        .iter()
        .filter(|frame| frame.kind() == FrameKind::Data)
    {
        match frame.data()? {
            (DataChannel::Output, bytes) => stdout.extend_from_slice(bytes),
            (DataChannel::Error, bytes) => stderr.extend_from_slice(bytes),
            (DataChannel::Input, _) => {}
        }
    }
    let last = frames.last().ok_or("missing outcome frame")?;
    assert_eq!(last.kind(), FrameKind::Outcome);
    let result = ProcessResult::decode_outcome(last.payload())?
        .map_err(|error| format!("exec outcome error: {error:?}"))?;
    assert_eq!(
        (result.termination, result.reason),
        (Termination::Exited(0), EndReason::Completed)
    );
    let descendant_pid = parse_descendant_pid(&stdout)
        .ok_or_else(|| format!("missing descendant pid in stdout: {stdout:?}"))?;
    let _sent = pid_tx.send(descendant_pid);
    assert!(
        String::from_utf8_lossy(&stderr).contains("err-before-exit"),
        "missing stderr output: {stderr:?}"
    );
    let probe = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(|| 42_u8),
    )
    .await
    .map_err(|_| "blocking pool exhausted by stuck Exec output reader")??;
    assert_eq!(probe, 42);
    Ok(())
}

#[test]
fn exec_exits_and_frees_blocking_pool_while_descendant_holds_output_pipes() -> TestResult {
    // Given: a short-lived Exec child that launches an idle background descendant inheriting
    // stdout and stderr, writes to both, and exits 0.
    let script = "$psi = New-Object System.Diagnostics.ProcessStartInfo; \
        $psi.FileName = 'powershell.exe'; \
        $psi.Arguments = '-NoProfile -Command Start-Sleep 60'; \
        $psi.UseShellExecute = $false; \
        $p = [System.Diagnostics.Process]::Start($psi); \
        [Console]::Out.WriteLine(\"DESC=$($p.Id)\"); [Console]::Out.Flush(); \
        [Console]::Error.WriteLine('err-before-exit'); [Console]::Error.Flush()";
    let spec = ProcessSpec::new(
        Some("powershell".to_owned()),
        vec![
            "-NoProfile".to_owned(),
            "-Command".to_owned(),
            script.to_owned(),
        ],
        None,
    )?;
    let request = ExecRequest::new(spec, false, 30_000)?;
    let mut guard = KillPidOnDrop(None);

    // Run serve_exec inside a dedicated Tokio runtime with a 2-thread blocking pool so stuck
    // ChildStdout/ChildStderr reads saturate the pool and block runtime Drop.
    let (pid_tx, pid_rx) = std_mpsc::channel::<u32>();
    let (done_tx, done_rx) = std_mpsc::channel::<TestResult>();
    let exec_thread = std::thread::spawn(move || {
        let outcome = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(2)
            .enable_all()
            .build()
            .map_err(Box::<dyn std::error::Error + Send + Sync>::from)
            .and_then(|runtime| {
                let inner = runtime.block_on(run_exec_and_probe_blocking_pool(request, pid_tx));
                drop(runtime);
                inner
            });
        let _sent = done_tx.send(outcome);
    });

    if let Ok(pid) = pid_rx.recv_timeout(Duration::from_secs(20)) {
        guard.0 = Some(pid);
    }
    let shutdown_start = Instant::now();
    let result = done_rx.recv_timeout(Duration::from_secs(15)).map_err(|_| {
        format!(
            "Exec runtime hung for {:?} while descendant {:?} held output pipes",
            shutdown_start.elapsed(),
            guard.0
        )
    })?;
    result?;
    let descendant_pid = guard.0.ok_or("missing descendant pid")?;
    assert!(
        process_alive(descendant_pid)?,
        "descendant {descendant_pid} should still be alive when Exec runtime exits"
    );
    drop(guard);
    exec_thread.join().map_err(|_| "exec thread panicked")?;
    Ok(())
}
