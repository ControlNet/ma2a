use std::{
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::Duration,
};

use tokio::io::AsyncWriteExt as _;

use super::{PIPE_BUFFER_SIZE, input_pipe, output_pipe};

struct ChildGuard {
    child: Option<Child>,
    marker: PathBuf,
}

impl ChildGuard {
    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        self.child
            .take()
            .ok_or_else(|| std::io::Error::other("child already consumed"))?
            .wait()
    }

    fn kill_and_reap(&mut self) -> std::io::Result<bool> {
        let Some(mut child) = self.child.take() else {
            return Ok(true);
        };
        if child.try_wait()?.is_some() {
            return Ok(true);
        }
        let _ = child.kill();
        let _status = child.wait()?;
        Ok(true)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take()
            && !matches!(child.try_wait(), Ok(Some(_)))
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_file(&self.marker);
    }
}

struct ProbeOutcome {
    result: std::io::Result<usize>,
    reaped: bool,
    reader_finished: bool,
}

async fn run_cancel_io_probe(
    marker: &Path,
    wait_timeout: Duration,
    write_marker: bool,
) -> std::io::Result<ProbeOutcome> {
    const SCRIPT: &str = "\
        [Console]::Out.WriteLine('ready'); [Console]::Out.Flush(); \
        while (-not (Test-Path -LiteralPath $env:MA2A_PIPE_MARKER)) { Start-Sleep -Milliseconds 10 }; \
        $s = [Console]::OpenStandardInput(); \
        $buf = New-Object byte[] 262144; $total = 0; \
        while (($n = $s.Read($buf, 0, $buf.Length)) -gt 0) { $total += $n }; \
        Write-Output $total";

    let (mut writer, child_stdin) = input_pipe().await?;
    let oversized_len = usize::try_from(PIPE_BUFFER_SIZE).unwrap_or(65_536) * 2;
    let oversized = vec![b'x'; oversized_len];
    writer.write_all(&oversized).await?;
    let flush = tokio::time::timeout(Duration::from_millis(50), writer.flush()).await;
    assert!(
        flush.is_err(),
        "expected flush to pend while child does not read"
    );
    assert!(writer.write_in_flight);

    let _stale = std::fs::remove_file(marker);
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-InputFormat", "None", "-Command", SCRIPT])
        .env("MA2A_PIPE_MARKER", marker)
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
        use std::io::BufRead as _;
        let mut lines = std::io::BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match lines.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let _ = line_tx.send(line);
                }
            }
        }
    });

    let body: std::io::Result<usize> = async {
        let ready = tokio::time::timeout(Duration::from_secs(10), line_rx.recv())
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "child ready timed out")
            })?
            .ok_or_else(|| std::io::Error::other("child exited before ready"))?;
        if ready.trim() != "ready" {
            return Err(std::io::Error::other(format!(
                "unexpected ready line: {ready:?}"
            )));
        }

        drop(writer);
        if write_marker {
            std::fs::write(marker, b"go")?;
        }
        let total_line = tokio::time::timeout(wait_timeout, line_rx.recv())
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "child drain timed out")
            })?
            .ok_or_else(|| std::io::Error::other("child exited before total"))?;
        let status = guard.wait()?;
        if !status.success() {
            return Err(std::io::Error::other(format!("child exited with {status}")));
        }
        total_line
            .trim()
            .parse::<usize>()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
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
    Ok(ProbeOutcome {
        result: body,
        reaped,
        reader_finished,
    })
}

#[tokio::test]
async fn child_pipes_use_explicit_64kib_buffers() -> std::io::Result<()> {
    let (reader, _child_stdout) = output_pipe().await?;
    let reader_info = reader.info()?;
    assert_eq!(reader_info.in_buffer_size, PIPE_BUFFER_SIZE);
    assert_eq!(reader_info.out_buffer_size, PIPE_BUFFER_SIZE);

    let (mut writer, _child_stdin) = input_pipe().await?;
    let full_buffer = vec![b'x'; usize::try_from(PIPE_BUFFER_SIZE).unwrap_or(65_536)];
    writer.write_all(&full_buffer).await?;
    tokio::time::timeout(Duration::from_secs(1), writer.flush())
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "buffer smaller than 64 KiB")
        })??;
    Ok(())
}

#[tokio::test]
async fn dropping_input_writer_with_pending_write_cancels_io_without_blocking()
-> std::io::Result<()> {
    let marker = std::env::temp_dir().join(format!("ma2a-pipe-cancel-{}.go", std::process::id()));
    let probe = run_cancel_io_probe(&marker, Duration::from_secs(10), true).await?;
    assert!(probe.reader_finished);
    let drained = probe.result?;
    let oversized_len = usize::try_from(PIPE_BUFFER_SIZE).unwrap_or(65_536) * 2;
    assert!(
        drained < oversized_len,
        "expected cancelled write to deliver less than {oversized_len} bytes, got {drained}"
    );
    Ok(())
}

#[tokio::test]
async fn dropping_input_writer_cancels_with_bracketed_marker_directory() -> std::io::Result<()> {
    let dir = std::env::temp_dir().join(format!("ma2a-pipe[{}]", std::process::id()));
    let _stale = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let probe = run_cancel_io_probe(&dir.join("marker.go"), Duration::from_secs(10), true).await;
    let _cleanup = std::fs::remove_dir_all(&dir);
    let probe = probe?;
    assert!(probe.reader_finished);
    let drained = probe.result?;
    let oversized_len = usize::try_from(PIPE_BUFFER_SIZE).unwrap_or(65_536) * 2;
    assert!(
        drained < oversized_len,
        "expected cancelled write to deliver less than {oversized_len} bytes, got {drained}"
    );
    Ok(())
}

#[tokio::test]
async fn stalled_child_fails_promptly_with_child_reaped() -> std::io::Result<()> {
    let marker = std::env::temp_dir().join(format!("ma2a-pipe-stall-{}.go", std::process::id()));
    let probe = tokio::time::timeout(
        Duration::from_secs(5),
        run_cancel_io_probe(&marker, Duration::from_millis(300), false),
    )
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "teardown exceeded 5s"))??;
    assert!(
        probe.reaped,
        "expected stalled child to be killed and reaped"
    );
    assert!(
        probe.reader_finished,
        "expected reader task teardown to finish"
    );
    let error = probe
        .result
        .err()
        .ok_or_else(|| std::io::Error::other("expected stalled child probe to time out"))?;
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    Ok(())
}
