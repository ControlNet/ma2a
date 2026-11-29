use std::time::Duration;

use tokio::io::AsyncWriteExt as _;

use super::{PIPE_BUFFER_SIZE, input_pipe, output_pipe};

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
    let (mut writer, child_stdin) = input_pipe().await?;
    let oversized = vec![b'x'; usize::try_from(PIPE_BUFFER_SIZE).unwrap_or(65_536) * 2];
    writer.write_all(&oversized).await?;
    let flush = tokio::time::timeout(Duration::from_millis(50), writer.flush()).await;
    assert!(
        flush.is_err(),
        "expected flush to pend while child does not read"
    );
    assert!(writer.write_in_flight);

    let marker = std::env::temp_dir().join(format!("ma2a-pipe-cancel-{}.go", std::process::id()));
    let _stale = std::fs::remove_file(&marker);
    let script = format!(
        "[Console]::Out.WriteLine('ready'); [Console]::Out.Flush(); \
         while (-not (Test-Path '{}')) {{ Start-Sleep -Milliseconds 10 }}; \
         $s = [Console]::OpenStandardInput(); \
         $buf = New-Object byte[] 262144; $total = 0; \
         while (($n = $s.Read($buf, 0, $buf.Length)) -gt 0) {{ $total += $n }}; \
         Write-Output $total",
        marker.display()
    );
    let mut child = std::process::Command::new("powershell")
        .args(["-NoProfile", "-InputFormat", "None", "-Command", &script])
        .stdin(child_stdin)
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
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
    let ready = tokio::time::timeout(Duration::from_secs(10), line_rx.recv())
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "child ready timed out"))?
        .ok_or_else(|| std::io::Error::other("child exited before ready"))?;
    assert_eq!(ready.trim(), "ready");

    drop(writer);
    std::fs::write(&marker, b"go")?;
    let total_line = tokio::time::timeout(Duration::from_secs(10), line_rx.recv())
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "child drain timed out"))?
        .ok_or_else(|| std::io::Error::other("child exited before total"))?;
    let _ = reader_task.await;
    let status = child.wait()?;
    let _cleanup = std::fs::remove_file(&marker);
    assert!(status.success(), "{status}");
    let drained: usize = total_line.trim().parse().expect("byte count");
    assert!(
        drained < oversized.len(),
        "expected cancelled write to deliver less than {} bytes, got {drained}",
        oversized.len()
    );
    Ok(())
}
