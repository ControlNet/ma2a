use std::{
    io::{self, BufRead as _},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use tokio::io::AsyncWriteExt as _;

use super::{PIPE_BUFFER_SIZE, input_pipe, output_pipe};

const READY_TIMEOUT: Duration = Duration::from_secs(10);

fn timed_out(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, message)
}

fn oversized_len() -> usize {
    usize::try_from(PIPE_BUFFER_SIZE).unwrap_or(65_536) * 2
}

struct ChildGuard {
    child: Option<Child>,
    marker: PathBuf,
}

impl ChildGuard {
    async fn wait_bounded(&mut self, timeout: Duration) -> io::Result<ExitStatus> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let child = self
                .child
                .as_mut()
                .ok_or_else(|| io::Error::other("child already consumed"))?;
            if let Some(status) = child.try_wait()? {
                self.child = None;
                return Ok(status);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(timed_out("child exit timed out"));
            }
            tokio::time::sleep((deadline - now).min(Duration::from_millis(20))).await;
        }
    }

    fn kill_and_reap(&mut self) -> io::Result<bool> {
        let Some(mut child) = self.child.take() else {
            return Ok(true);
        };
        if child.try_wait()?.is_none() {
            let _ = child.kill();
            let _status = child.wait()?;
        }
        Ok(true)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.kill_and_reap();
        let _ = std::fs::remove_file(&self.marker);
    }
}

struct ProbeOptions {
    wait_timeout: Duration,
    exit_timeout: Duration,
    write_marker: bool,
    exit_delay_secs: u32,
}

impl ProbeOptions {
    const NORMAL: Self = Self {
        wait_timeout: Duration::from_secs(10),
        exit_timeout: Duration::from_secs(10),
        write_marker: true,
        exit_delay_secs: 0,
    };
}

struct ProbeOutcome {
    result: io::Result<usize>,
    reaped: bool,
    reader_finished: bool,
    post_ready_elapsed: Duration,
}

async fn run_cancel_io_probe(marker: &Path, options: ProbeOptions) -> io::Result<ProbeOutcome> {
    const SCRIPT: &str = "\
        [Console]::Out.WriteLine('ready'); [Console]::Out.Flush(); \
        while (-not (Test-Path -LiteralPath $env:MA2A_PIPE_MARKER)) { Start-Sleep -Milliseconds 10 }; \
        $s = [Console]::OpenStandardInput(); \
        $buf = New-Object byte[] 262144; $total = 0; \
        while (($n = $s.Read($buf, 0, $buf.Length)) -gt 0) { $total += $n }; \
        [Console]::Out.WriteLine($total); [Console]::Out.Flush(); \
        if ($env:MA2A_PIPE_EXIT_DELAY -and [int]$env:MA2A_PIPE_EXIT_DELAY -gt 0) { Start-Sleep -Seconds ([int]$env:MA2A_PIPE_EXIT_DELAY) }";

    let (mut writer, child_stdin) = input_pipe().await?;
    writer.write_all(&vec![b'x'; oversized_len()]).await?;
    let flush = tokio::time::timeout(Duration::from_millis(50), writer.flush()).await;
    assert!(flush.is_err(), "flush should pend while unread");
    assert!(writer.write_in_flight);

    let _stale = std::fs::remove_file(marker);
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-InputFormat", "None", "-Command", SCRIPT])
        .env("MA2A_PIPE_MARKER", marker)
        .env("MA2A_PIPE_EXIT_DELAY", options.exit_delay_secs.to_string())
        .stdin(child_stdin)
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let mut guard = ChildGuard {
        child: Some(child),
        marker: marker.to_path_buf(),
    };

    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel();
    let reader_task = tokio::task::spawn_blocking(move || {
        let mut lines = io::BufReader::new(stdout);
        let mut line = String::new();
        while lines.read_line(&mut line).is_ok_and(|n| n > 0) {
            let _ = line_tx.send(std::mem::take(&mut line));
        }
    });

    let mut post_ready_start = None;
    let body: io::Result<usize> = async {
        let ready = tokio::time::timeout(READY_TIMEOUT, line_rx.recv())
            .await
            .map_err(|_| timed_out("child ready timed out"))?
            .ok_or_else(|| io::Error::other("child exited before ready"))?;
        if ready.trim() != "ready" {
            return Err(io::Error::other(format!("unexpected ready: {ready:?}")));
        }
        post_ready_start = Some(Instant::now());

        drop(writer);
        if options.write_marker {
            std::fs::write(marker, b"go")?;
        }
        let total_line = tokio::time::timeout(options.wait_timeout, line_rx.recv())
            .await
            .map_err(|_| timed_out("child drain timed out"))?
            .ok_or_else(|| io::Error::other("child exited before total"))?;
        let status = guard.wait_bounded(options.exit_timeout).await?;
        if !status.success() {
            return Err(io::Error::other(format!("child exited with {status}")));
        }
        total_line
            .trim()
            .parse::<usize>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
    .await;

    let reaped = if body.is_err() {
        guard.kill_and_reap()?
    } else {
        true
    };
    let reader_finished = tokio::time::timeout(Duration::from_secs(2), reader_task)
        .await
        .is_ok();
    let post_ready_elapsed = post_ready_start.map_or(Duration::ZERO, |started| started.elapsed());
    Ok(ProbeOutcome {
        result: body,
        reaped,
        reader_finished,
        post_ready_elapsed,
    })
}

fn assert_cancelled(probe: ProbeOutcome) -> io::Result<()> {
    assert!(probe.reader_finished);
    let drained = probe.result?;
    let limit = oversized_len();
    assert!(drained < limit, "drained {drained} >= {limit}");
    Ok(())
}

async fn assert_timeout_probe(
    marker: &Path,
    options: ProbeOptions,
    expected: (&str, Duration),
) -> io::Result<()> {
    let (message, max_post_ready) = expected;
    let budget = READY_TIMEOUT + max_post_ready;
    let probe = tokio::time::timeout(budget, run_cancel_io_probe(marker, options))
        .await
        .map_err(|_| timed_out("probe exceeded startup + teardown budget"))??;
    assert!(probe.reaped, "stalled child was not reaped");
    assert!(probe.reader_finished, "reader task did not finish");
    assert!(
        probe.post_ready_elapsed < max_post_ready,
        "post-ready teardown took {:?}, expected < {max_post_ready:?}",
        probe.post_ready_elapsed
    );
    let error = probe
        .result
        .err()
        .ok_or_else(|| io::Error::other("expected probe to time out"))?;
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(error.to_string().contains(message), "unexpected: {error}");
    Ok(())
}

#[tokio::test]
async fn child_pipes_use_explicit_64kib_buffers() -> io::Result<()> {
    let (reader, _child_stdout) = output_pipe().await?;
    let info = reader.info()?;
    assert_eq!(info.in_buffer_size, PIPE_BUFFER_SIZE);
    assert_eq!(info.out_buffer_size, PIPE_BUFFER_SIZE);

    let (mut writer, _child_stdin) = input_pipe().await?;
    let full = vec![b'x'; usize::try_from(PIPE_BUFFER_SIZE).unwrap_or(65_536)];
    writer.write_all(&full).await?;
    tokio::time::timeout(Duration::from_secs(1), writer.flush())
        .await
        .map_err(|_| timed_out("buffer smaller than 64 KiB"))??;
    Ok(())
}

#[tokio::test]
async fn dropping_input_writer_with_pending_write_cancels_io_without_blocking() -> io::Result<()> {
    let marker = std::env::temp_dir().join(format!("ma2a-pipe-cancel-{}.go", std::process::id()));
    assert_cancelled(run_cancel_io_probe(&marker, ProbeOptions::NORMAL).await?)
}

#[tokio::test]
async fn dropping_input_writer_cancels_with_bracketed_marker_directory() -> io::Result<()> {
    let dir = std::env::temp_dir().join(format!("ma2a-pipe[{}]", std::process::id()));
    let _stale = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let probe = run_cancel_io_probe(&dir.join("marker.go"), ProbeOptions::NORMAL).await;
    let _cleanup = std::fs::remove_dir_all(&dir);
    assert_cancelled(probe?)
}

#[tokio::test]
async fn stalled_child_fails_promptly_with_child_reaped() -> io::Result<()> {
    let marker = std::env::temp_dir().join(format!("ma2a-pipe-stall-{}.go", std::process::id()));
    let options = ProbeOptions {
        wait_timeout: Duration::from_millis(300),
        exit_timeout: Duration::from_secs(2),
        write_marker: false,
        ..ProbeOptions::NORMAL
    };
    assert_timeout_probe(
        &marker,
        options,
        ("child drain timed out", Duration::from_secs(5)),
    )
    .await
}

#[tokio::test]
async fn child_delaying_exit_after_reporting_total_times_out_and_is_reaped() -> io::Result<()> {
    let marker =
        std::env::temp_dir().join(format!("ma2a-pipe-exit-delay-{}.go", std::process::id()));
    let options = ProbeOptions {
        exit_timeout: Duration::from_millis(300),
        exit_delay_secs: 30,
        ..ProbeOptions::NORMAL
    };
    assert_timeout_probe(
        &marker,
        options,
        ("child exit timed out", Duration::from_secs(10)),
    )
    .await
}
