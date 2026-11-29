//! Cancellable overlapped child pipes on Windows.
//!
//! Tokio's Windows `ChildStdin`, `ChildStdout`, and `ChildStderr` run synchronous `WriteFile`
//! and `ReadFile` calls on the blocking pool, so dropping a reader or writer task leaves a
//! blocking thread stuck whenever a descendant inherited the handle. Using IOCP-backed
//! named-pipe endpoints with an owner-only DACL lets callers drop and cancel them without
//! blocking-pool tasks.

use std::{
    fmt::Write as _,
    fs::OpenOptions,
    io,
    num::NonZeroU8,
    pin::Pin,
    process::Stdio,
    task::{Context, Poll},
};

use interprocess::os::windows::{
    named_pipe::{PipeListenerOptions, PipeMode, pipe_mode, tokio::PipeStream},
    security_descriptor::SecurityDescriptor,
};
use tokio::io::AsyncWrite;

/// Overlapped byte-stream reader paired with a child's synchronous stdout or stderr handle.
pub(crate) type OutputReader = PipeStream<pipe_mode::Bytes, pipe_mode::None>;

/// Overlapped byte-stream writer paired with a child's synchronous stdin handle.
///
/// `PipeStream`'s default `AsyncWrite::poll_flush` and `Drop` call `FlushFileBuffers` on a
/// blocking thread or via `interprocess`'s linger pool, which would block until the child read
/// or closed stdin. Bypassing both keeps abandoned writes and process exits non-blocking while
/// closing the handle without `DisconnectNamedPipe` still preserves buffered data for the child.
#[derive(Debug)]
pub(crate) struct InputWriter(PipeStream<pipe_mode::None, pipe_mode::Bytes>);

impl Drop for InputWriter {
    fn drop(&mut self) {
        self.0.assume_flushed();
    }
}

impl AsyncWrite for InputWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.assume_flushed();
        Poll::Ready(Ok(()))
    }
}

fn private_pipe_options() -> io::Result<(String, PipeListenerOptions<'static>)> {
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    let mut hex = String::with_capacity(32);
    for byte in nonce {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    let path = format!(r"\\.\pipe\ma2a-child-{hex}");
    let sddl = crate::windows_security::current_process_user_sid()?.private_pipe_sddl()?;
    let sddl = widestring::U16CString::from_str(sddl)
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let options = PipeListenerOptions::new()
        .path(path.clone())
        .mode(PipeMode::Bytes)
        // Interprocess prepares the next server instance during `accept`, so one spare slot
        // is required before the listener is dropped immediately afterwards.
        .instance_limit(NonZeroU8::new(2))
        .accept_remote(false)
        .security_descriptor(Some(SecurityDescriptor::deserialize(&sddl)?));
    Ok((path, options))
}

/// Creates one owner-private overlapped pipe pair: an async read end for the parent and a
/// synchronous write `Stdio` handle for the child.
pub(crate) async fn output_pipe() -> io::Result<(OutputReader, Stdio)> {
    let (path, options) = private_pipe_options()?;
    let listener = options.create_tokio_recv_only::<pipe_mode::Bytes>()?;
    let write_end = OpenOptions::new().write(true).open(&path)?;
    let read_end = listener.accept().await?;
    drop(listener);
    Ok((read_end, Stdio::from(write_end)))
}

/// Creates one owner-private overlapped pipe pair: an async write end for the parent and a
/// synchronous read `Stdio` handle for the child.
pub(crate) async fn input_pipe() -> io::Result<(InputWriter, Stdio)> {
    let (path, options) = private_pipe_options()?;
    let listener = options.create_tokio_send_only::<pipe_mode::Bytes>()?;
    let read_end = OpenOptions::new().read(true).open(&path)?;
    let write_end = listener.accept().await?;
    drop(listener);
    Ok((InputWriter(write_end), Stdio::from(read_end)))
}
