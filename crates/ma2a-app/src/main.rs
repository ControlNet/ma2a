//! Installed MA2A command and singleton daemon entry point.

#![cfg_attr(not(windows), forbid(unsafe_code))]
#![cfg_attr(windows, deny(unsafe_code))]

use std::{io, path::PathBuf, process::ExitCode};

use ma2a_runtime::{
    api,
    ipc::{IpcPaths, LocalApiClient},
};
mod a2a;
mod cli;
mod commands;
mod credential_command;
mod daemon;
mod daemon_control;
mod error;
mod output;
#[cfg(all(test, unix))]
mod test_daemon;

use error::AppError;

mod embedded_web {
    include!(concat!(env!("OUT_DIR"), "/embedded_web.rs"));
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> ExitCode {
    std::hint::black_box(embedded_web::WEB_ASSETS);
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    let parsed = cli::Cli::parse_safe(arguments);
    let cli = match parsed {
        Ok(cli) => cli,
        Err(error) if error.kind() == clap::error::ErrorKind::InvalidSubcommand => {
            eprintln!("unknown command; run ma2a --help");
            return ExitCode::from(2);
        }
        Err(error) => {
            let code = if error.use_stderr() { 2 } else { 0 };
            let _rendered = error.print();
            return ExitCode::from(code);
        }
    };
    match Box::pin(run(cli)).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(error.exit_code())
        }
    }
}

async fn run(cli: cli::Cli) -> Result<(), AppError> {
    // A supervisor reads its launch record and needs no state directory of its own.
    if matches!(cli.command, cli::Command::ProcessSupervisor) {
        return commands::supervisor::run().await;
    }
    let state_dir = match cli.state_dir {
        Some(path) => path,
        None => default_state_dir()?,
    };
    let paths = IpcPaths::new(&state_dir)?;
    match cli.command {
        cli::Command::Start => {
            let outcome = daemon_control::start(&state_dir, &paths).await?;
            match outcome {
                daemon_control::StartOutcome::Started => println!("daemon started"),
                daemon_control::StartOutcome::AlreadyRunning => println!("daemon already running"),
            }
            Ok(())
        }
        cli::Command::Restart => {
            daemon_control::restart(&state_dir, &paths).await?;
            println!("daemon restarted");
            Ok(())
        }
        cli::Command::Stop => {
            daemon_control::stop(&paths).await?;
            println!("daemon stopped");
            Ok(())
        }
        cli::Command::Daemon => {
            commands::remote::exit_with(daemon::run(state_dir, paths, false).await)
        }
        cli::Command::DaemonDetached => {
            commands::remote::exit_with(daemon::run(state_dir, paths, true).await)
        }
        cli::Command::Status { json } => {
            call((&state_dir, paths), api::Command::snapshot_fetch(), json).await
        }
        cli::Command::Endpoint { command } => match command {
            cli::EndpointCommand::Show { json } => {
                call(
                    (&state_dir, paths),
                    commands::workflows::unit_command("endpoint_info")?,
                    json,
                )
                .await
            }
        },
        cli::Command::Space { command } => {
            commands::workflows::run_space(&state_dir, paths, command).await
        }
        cli::Command::Relay { command } => {
            commands::workflows::run_relay(&state_dir, paths, command).await
        }
        cli::Command::Echo(arguments) => {
            commands::workflows::run_echo(&state_dir, paths, arguments).await
        }
        cli::Command::Service { command } => {
            commands::services::run(&state_dir, paths, command).await
        }
        cli::Command::Ops { json } => commands::services::operations(&state_dir, paths, json).await,
        cli::Command::File(arguments) => commands::remote::files::run(paths, arguments).await,
        cli::Command::Exec(arguments) => commands::remote::process::exec(paths, arguments).await,
        cli::Command::Shell(arguments) => commands::remote::process::shell(paths, arguments).await,
        cli::Command::Proxy { command } => commands::remote::proxy::run(paths, command).await,
        cli::Command::Process(arguments) => {
            commands::remote::hosted::run(&state_dir, paths, arguments).await
        }
        cli::Command::Agent(arguments) => {
            Box::pin(commands::agents::run(&state_dir, paths, arguments)).await
        }
        cli::Command::A2a {
            command: cli::A2aCommand::Serve { listen, token_file },
        } => a2a::serve(&state_dir, paths, (listen, token_file)).await,
        cli::Command::ProcessSupervisor => commands::supervisor::run().await,
        cli::Command::Ui { command } => commands::workflows::run_ui(&state_dir, command).await,
    }
}

/// Sends one command to a running daemon and returns its raw response frame.
async fn request(
    runtime: (&std::path::Path, IpcPaths),
    command: api::Command,
) -> Result<Vec<u8>, AppError> {
    let (_, paths) = runtime;
    daemon_control::require(&paths).await?;
    Ok(LocalApiClient::new(paths).call(&command).await?)
}

async fn call(
    runtime: (&std::path::Path, IpcPaths),
    command: api::Command,
    json: bool,
) -> Result<(), AppError> {
    let response = request(runtime, command).await?;
    let document: serde_json::Value =
        serde_json::from_slice(&response).map_err(io::Error::other)?;
    // A Runtime error envelope carries no result, so it is reported as the typed
    // protocol error it is instead of being parsed as human output.
    let outcome = output::reject_runtime_error(&document);
    if json {
        output::write_json(&response)?;
    } else if outcome.is_ok() {
        output::write_human(&document)?;
    }
    outcome
}

fn default_state_dir() -> Result<PathBuf, AppError> {
    resolve_state_dir(|name| std::env::var_os(name))
}

fn resolve_state_dir(
    get: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<PathBuf, AppError> {
    let non_empty = |name| get(name).filter(|value| !value.is_empty());
    #[cfg(windows)]
    let root =
        PathBuf::from(non_empty("LOCALAPPDATA").ok_or(AppError::Usage("LOCALAPPDATA is not set"))?);
    #[cfg(unix)]
    let root = match non_empty("XDG_STATE_HOME") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(non_empty("HOME").ok_or(AppError::Usage("HOME is not set"))?)
            .join(".local/state"),
    };
    Ok(root.join("ma2a"))
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsString, path::PathBuf};

    use super::{AppError, embedded_web, resolve_state_dir};

    #[test]
    fn embedded_frontend_is_present_when_binary_is_built() {
        assert!(!embedded_web::WEB_ASSETS.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn default_state_dir_treats_empty_env_vars_as_unset() {
        let lookup = |xdg: Option<&'static str>, home: Option<&'static str>| {
            move |name: &str| match name {
                "XDG_STATE_HOME" => xdg.map(OsString::from),
                "HOME" => home.map(OsString::from),
                _ => None,
            }
        };

        assert_eq!(
            resolve_state_dir(lookup(Some(""), Some("/srv/demo"))).ok(),
            Some(PathBuf::from("/srv/demo/.local/state/ma2a"))
        );
        assert_eq!(
            resolve_state_dir(lookup(None, Some("/srv/demo"))).ok(),
            Some(PathBuf::from("/srv/demo/.local/state/ma2a"))
        );
        assert_eq!(
            resolve_state_dir(lookup(Some("/var/state"), Some("/srv/demo"))).ok(),
            Some(PathBuf::from("/var/state/ma2a"))
        );
        assert!(matches!(
            resolve_state_dir(lookup(Some(""), Some(""))),
            Err(AppError::Usage("HOME is not set"))
        ));
        assert!(matches!(
            resolve_state_dir(lookup(None, Some(""))),
            Err(AppError::Usage("HOME is not set"))
        ));
    }

    #[cfg(windows)]
    #[test]
    fn default_state_dir_treats_empty_env_vars_as_unset() {
        let lookup = |local: Option<&'static str>| {
            move |name: &str| match name {
                "LOCALAPPDATA" => local.map(OsString::from),
                _ => None,
            }
        };

        assert!(matches!(
            resolve_state_dir(lookup(Some(""))),
            Err(AppError::Usage("LOCALAPPDATA is not set"))
        ));
        assert!(matches!(
            resolve_state_dir(lookup(None)),
            Err(AppError::Usage("LOCALAPPDATA is not set"))
        ));
        assert_eq!(
            resolve_state_dir(lookup(Some(r"C:\Users\demo\AppData\Local"))).ok(),
            Some(PathBuf::from(r"C:\Users\demo\AppData\Local").join("ma2a"))
        );
    }
}
