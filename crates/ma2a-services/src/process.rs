//! Child process construction, whole-group termination, and exit classification.

use std::{path::PathBuf, process::ExitStatus};

use ma2a_core::service::{ProcessSpec, ServiceError, Termination};

#[cfg(windows)]
#[path = "process_pipe_windows.rs"]
pub(crate) mod pipe_windows;

/// Async stdin handle for a spawned child process.
#[cfg(windows)]
pub(crate) type StdinWriter = pipe_windows::InputWriter;
/// Async stdin handle for a spawned child process.
#[cfg(not(windows))]
pub(crate) type StdinWriter = tokio::process::ChildStdin;

/// Async stdout handle for a spawned child process.
#[cfg(windows)]
pub(crate) type StdoutReader = pipe_windows::OutputReader;
/// Async stdout handle for a spawned child process.
#[cfg(not(windows))]
pub(crate) type StdoutReader = tokio::process::ChildStdout;

/// Async stderr handle for a spawned child process.
#[cfg(windows)]
pub(crate) type StderrReader = pipe_windows::OutputReader;
/// Async stderr handle for a spawned child process.
#[cfg(not(windows))]
pub(crate) type StderrReader = tokio::process::ChildStderr;

/// Async stdio handles attached to a spawned child process.
pub(crate) struct ChildPipes {
    pub(crate) stdin: Option<StdinWriter>,
    pub(crate) stdout: Option<StdoutReader>,
    pub(crate) stderr: Option<StderrReader>,
}

/// Attaches non-blocking child stdio pipes, spawns `command`, and drops the parent's `Command`
/// (and any child-side pipe ends it holds) immediately afterwards.
#[cfg_attr(
    not(windows),
    expect(
        clippy::unused_async,
        reason = "Windows pipe creation awaits named-pipe connection"
    )
)]
pub(crate) async fn spawn(
    mut command: tokio::process::Command,
    with_stdin: bool,
) -> std::io::Result<(Spawned, ChildPipes)> {
    #[cfg(windows)]
    let (stdin, stdout, stderr) = {
        let stdin = if with_stdin {
            let (in_write, in_read) = pipe_windows::input_pipe().await?;
            command.stdin(in_read);
            Some(in_write)
        } else {
            command.stdin(std::process::Stdio::null());
            None
        };
        let (out_read, out_write) = pipe_windows::output_pipe().await?;
        let (err_read, err_write) = pipe_windows::output_pipe().await?;
        command.stdout(out_write).stderr(err_write);
        (stdin, Some(out_read), Some(err_read))
    };
    #[cfg(not(windows))]
    command
        .stdin(if with_stdin {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = command.spawn()?;
    drop(command);
    #[cfg(not(windows))]
    let (child, stdin, stdout, stderr) = {
        let mut child = child;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        (child, stdin, stdout, stderr)
    };
    Ok((
        Spawned::new(child),
        ChildPipes {
            stdin,
            stdout,
            stderr,
        },
    ))
}

/// Returns the absolute working directory for a spec: its `cwd`, else the home directory.
pub(crate) fn working_directory(spec: &ProcessSpec) -> Result<PathBuf, ServiceError> {
    let directory = match spec.cwd() {
        Some(cwd) => PathBuf::from(cwd),
        None => std::env::home_dir().ok_or(ServiceError::SpawnFailed)?,
    };
    if directory.is_absolute() {
        Ok(directory)
    } else {
        Err(ServiceError::InvalidInput)
    }
}

/// Builds a command from typed argv; nothing is ever interpreted by a shell.
pub(crate) fn command(
    program: &str,
    spec: &ProcessSpec,
) -> Result<tokio::process::Command, ServiceError> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(spec.args())
        .current_dir(working_directory(spec)?)
        .envs(spec.env().iter().map(|(name, value)| (name, value)))
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    Ok(command)
}

/// One spawned child and the process-group ID captured before it could be reaped.
#[derive(Debug)]
pub(crate) struct Spawned {
    pub(crate) child: tokio::process::Child,
    #[cfg(unix)]
    group: Option<u32>,
}

impl Spawned {
    /// Records the child's process ID, which is its process-group ID on Unix.
    #[cfg_attr(
        not(unix),
        expect(
            clippy::missing_const_for_fn,
            reason = "only the Unix build captures a group ID at construction"
        )
    )]
    pub(crate) fn new(child: tokio::process::Child) -> Self {
        Self {
            #[cfg(unix)]
            group: child.id(),
            child,
        }
    }

    /// Returns the process-group ID captured at spawn (Unix).
    #[cfg(unix)]
    pub(crate) const fn group(&self) -> Option<u32> {
        self.group
    }

    /// Kills the child and, on Unix, every process left in its process group.
    ///
    /// The group ID is captured at spawn because the child's own ID is unavailable once it
    /// was reaped. Windows kills only the direct child; descendants that detach are a
    /// documented limitation.
    pub(crate) fn kill_all(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self
            .group
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw)
        {
            let _signalled =
                rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _killed = self.child.start_kill();
    }
}

/// Classifies an exit status without exposing platform detail beyond code or signal.
pub(crate) fn termination(status: ExitStatus) -> Termination {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status
            .signal()
            .and_then(|signal| u32::try_from(signal).ok())
        {
            return Termination::Signaled(signal);
        }
    }
    status.code().map_or(Termination::Unknown, |code| {
        Termination::Exited(u32::from_ne_bytes(code.to_ne_bytes()))
    })
}
