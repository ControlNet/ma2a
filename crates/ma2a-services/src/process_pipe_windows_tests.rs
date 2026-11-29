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

    drop(writer);
    drop(child_stdin);
    Ok(())
}
