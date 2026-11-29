#![allow(unsafe_code, reason = "audited Windows named-pipe FFI boundary")]

//! Cancellable overlapped child pipes on Windows.
//!
//! Tokio's Windows `ChildStdin`, `ChildStdout`, and `ChildStderr` run synchronous `WriteFile`
//! and `ReadFile` calls on the blocking pool, so dropping a reader or writer task leaves a
//! blocking thread stuck whenever a descendant inherited the handle. Using IOCP-backed
//! named-pipe endpoints with an owner-only DACL lets callers drop and cancel them without
//! blocking-pool tasks.

use std::{
    ffi::c_void,
    fmt::Write as _,
    fs::OpenOptions,
    io,
    os::windows::io::AsRawHandle as _,
    pin::Pin,
    process::Stdio,
    ptr,
    task::{Context, Poll, ready},
};

use tokio::{
    io::AsyncWrite,
    net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions},
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    },
    System::IO::CancelIoEx,
};

/// Kernel buffer hint for child stdio pipes, replacing the 512-byte interprocess default.
const PIPE_BUFFER_SIZE: u32 = 64 * 1024;

/// Overlapped byte-stream reader paired with a child's synchronous stdout or stderr handle.
pub(crate) type OutputReader = NamedPipeServer;

/// Overlapped byte-stream writer paired with a child's synchronous stdin handle.
///
/// `NamedPipeServer::poll_flush` is a no-op and `mio`'s `NamedPipe::write` returns `Ok(len)` as
/// soon as an overlapped `WriteFile` is queued. `poll_flush` therefore waits until the in-flight
/// overlapped write finishes (and surfaces any completion error), and `Drop` cancels any still-
/// pending write via `CancelIoEx` so abandoned buffers and pipe handles are released at once
/// instead of waiting for a descendant to read or exit.
#[derive(Debug)]
pub(crate) struct InputWriter {
    inner: NamedPipeServer,
    write_in_flight: bool,
}

impl Drop for InputWriter {
    fn drop(&mut self) {
        if self.write_in_flight {
            // SAFETY: [Category 8 - FFI boundary] `self.inner` holds a live named-pipe handle for
            // the lifetime of `self`; passing a null OVERLAPPED cancels pending I/O on this handle
            // from the current process without touching completed writes.
            unsafe { CancelIoEx(self.inner.as_raw_handle(), ptr::null_mut()) };
        }
    }
}

impl AsyncWrite for InputWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(written)) = &poll
            && *written > 0
        {
            self.write_in_flight = true;
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.write_in_flight {
            match self.inner.try_write(&[]) {
                Ok(_) => {
                    self.write_in_flight = false;
                    return Poll::Ready(Ok(()));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if let Err(error) = ready!(self.inner.poll_write_ready(cx)) {
                        self.write_in_flight = false;
                        return Poll::Ready(Err(error));
                    }
                }
                Err(error) => {
                    self.write_in_flight = false;
                    return Poll::Ready(Err(error));
                }
            }
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

struct SecurityDescriptorGuard(PSECURITY_DESCRIPTOR);

impl Drop for SecurityDescriptorGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: [Category 8 - FFI boundary] `self.0` was allocated by
            // ConvertStringSecurityDescriptorToSecurityDescriptorW via LocalAlloc and is freed once.
            unsafe { LocalFree(self.0) };
        }
    }
}

fn private_pipe_path() -> io::Result<String> {
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    let mut hex = String::with_capacity(32);
    for byte in nonce {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(format!(r"\\.\pipe\ma2a-child-{hex}"))
}

fn create_private_pipe(options: &ServerOptions, path: &str) -> io::Result<NamedPipeServer> {
    let sddl = crate::windows_security::current_process_user_sid()?
        .private_pipe_sddl()?
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: [Category 8 - FFI boundary] `sddl` is a live NUL-terminated UTF-16 string and
    // `descriptor` is a valid writable out-pointer.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            ptr::null_mut(),
        )
    };
    if converted == 0 {
        return Err(io::Error::last_os_error());
    }
    let guard = SecurityDescriptorGuard(descriptor);
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(u32::MAX),
        lpSecurityDescriptor: guard.0,
        bInheritHandle: 0,
    };
    // SAFETY: [Category 8 - FFI boundary] `attributes` is a valid initialized SECURITY_ATTRIBUTES
    // whose `lpSecurityDescriptor` remains valid for the duration of this synchronous call.
    unsafe {
        options.create_with_security_attributes_raw(path, (&raw mut attributes).cast::<c_void>())
    }
}

fn base_server_options() -> ServerOptions {
    let mut options = ServerOptions::new();
    options
        .pipe_mode(PipeMode::Byte)
        .reject_remote_clients(true)
        .first_pipe_instance(true)
        .max_instances(1)
        .in_buffer_size(PIPE_BUFFER_SIZE)
        .out_buffer_size(PIPE_BUFFER_SIZE);
    options
}

/// Creates one owner-private overlapped pipe pair: an async read end for the parent and a
/// synchronous write `Stdio` handle for the child.
pub(crate) async fn output_pipe() -> io::Result<(OutputReader, Stdio)> {
    let path = private_pipe_path()?;
    let mut options = base_server_options();
    options.access_inbound(true).access_outbound(false);
    let read_end = create_private_pipe(&options, &path)?;
    let write_end = OpenOptions::new().write(true).open(&path)?;
    read_end.connect().await?;
    Ok((read_end, Stdio::from(write_end)))
}

/// Creates one owner-private overlapped pipe pair: an async write end for the parent and a
/// synchronous read `Stdio` handle for the child.
pub(crate) async fn input_pipe() -> io::Result<(InputWriter, Stdio)> {
    let path = private_pipe_path()?;
    let mut options = base_server_options();
    options.access_inbound(false).access_outbound(true);
    let write_end = create_private_pipe(&options, &path)?;
    let read_end = OpenOptions::new().read(true).open(&path)?;
    write_end.connect().await?;
    Ok((
        InputWriter {
            inner: write_end,
            write_in_flight: false,
        },
        Stdio::from(read_end),
    ))
}

#[cfg(test)]
#[path = "process_pipe_windows_tests.rs"]
mod tests;
