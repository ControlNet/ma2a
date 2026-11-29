//! Cancellable overlapped output pipes for supervised Windows children.
//!
//! Tokio's Windows `ChildStdout` and `ChildStderr` run synchronous `ReadFile` calls on the
//! blocking pool, so aborting a reader task at the drain deadline leaves a blocking thread
//! stuck whenever a descendant inherited the write end. Using IOCP-backed named-pipe readers
//! with an owner-only DACL lets the drain deadline drop and cancel both readers immediately.

use std::{fmt::Write as _, fs::OpenOptions, io, num::NonZeroU8, process::Stdio};

use interprocess::os::windows::{
    named_pipe::{PipeListenerOptions, PipeMode, pipe_mode, tokio::PipeStream},
    security_descriptor::SecurityDescriptor,
};

/// Overlapped byte-stream reader paired with a child's synchronous stdout or stderr handle.
pub(super) type OutputReader = PipeStream<pipe_mode::Bytes, pipe_mode::None>;

/// Creates one owner-private overlapped pipe pair: an async read end for the supervisor and a
/// synchronous write `Stdio` handle for the child.
pub(super) async fn output_pipe() -> io::Result<(OutputReader, Stdio)> {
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
    let listener = PipeListenerOptions::new()
        .path(path.as_str())
        .mode(PipeMode::Bytes)
        // Interprocess prepares the next server instance during `accept`, so one spare slot
        // is required before the listener is dropped immediately afterwards.
        .instance_limit(NonZeroU8::new(2))
        .accept_remote(false)
        .security_descriptor(Some(SecurityDescriptor::deserialize(&sddl)?))
        .create_tokio_recv_only::<pipe_mode::Bytes>()?;
    let write_end = OpenOptions::new().write(true).open(&path)?;
    let read_end = listener.accept().await?;
    drop(listener);
    Ok((read_end, Stdio::from(write_end)))
}
