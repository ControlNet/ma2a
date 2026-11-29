//! `ma2a a2a serve`: this Runtime's Agents, and other Endpoints' through it, as an A2A v1.0
//! JSON-RPC 2.0 server over HTTP (`docs/protocol/a2a-adapter.md`).
//!
//! The adapter is a same-user local API client. A2A callers have no Endpoint identity, so
//! it acts as this Runtime's local operator for its own Agents and as this Endpoint for
//! another Endpoint's. It listens on loopback only, behind a bearer token that is random
//! per run, written to a file only this user can read, and never printed or logged.

use std::{
    io::{self, Write as _},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use ma2a_runtime::ipc::IpcPaths;
use serde_json::json;

use crate::AppError;

mod artifact;
mod backend;
mod card;
mod http;
mod list;
mod mapping;
mod methods;
mod remote;
mod rpc;
mod stream;
mod time;
mod token_file;
mod view;

/// How long a stop waits for open requests and streams to finish.
const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Resolves once the adapter is asked to stop: Ctrl-C, or `SIGTERM` on Unix.
async fn stopped() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _interrupted = tokio::signal::ctrl_c() => {}
                _terminated = terminate.recv() => {}
            }
            return;
        }
    }
    let _interrupted = tokio::signal::ctrl_c().await;
}

/// Serves until stopped, then removes the token file.
pub(crate) async fn serve(
    state_dir: &Path,
    paths: IpcPaths,
    (listen, token_file): (SocketAddr, Option<PathBuf>),
) -> Result<(), AppError> {
    if !listen.ip().is_loopback() {
        return Err(AppError::Usage(
            "--listen takes a loopback address: the adapter acts as this Runtime's operator",
        ));
    }
    crate::daemon_control::require(&paths).await?;
    serve_after_daemon(state_dir, paths, (listen, token_file)).await
}

async fn serve_after_daemon(
    state_dir: &Path,
    paths: IpcPaths,
    (listen, token_file): (SocketAddr, Option<PathBuf>),
) -> Result<(), AppError> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let token_file = token_file.unwrap_or_else(|| state_dir.join("a2a-token"));
    let mut secret = [0_u8; 32];
    getrandom::fill(&mut secret).map_err(|_| io::Error::other("random source failed"))?;
    let token = blake3::Hash::from_bytes(secret).to_hex().to_string();
    let claim = token_file::claim_published(&token_file, &token)?;
    let _published = token_file::Published {
        path: claim.path(),
        token: &token,
    };
    let origin = format!("http://{}", listener.local_addr()?);
    let ready = json!({"url": origin, "token_file": claim.path().display().to_string()});
    writeln!(io::stdout().lock(), "{ready}")?;
    let shared = http::Shared {
        backend: backend::Backend {
            state_dir: state_dir.to_path_buf(),
            paths,
        },
        token: Arc::from(token.as_str()),
        origin: Arc::from(origin),
    };
    // Open streams may last as long as their tasks, so a stop waits for them only briefly.
    let stopping = tokio_util::sync::CancellationToken::new();
    let signalled = stopping.clone();
    let signal = tokio::spawn(async move {
        stopped().await;
        signalled.cancel();
    });
    ma2a_runtime::web::serve_connections(listener, http::router(shared), (stopping, STOP_GRACE))
        .await;
    signal.abort();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use ma2a_runtime::ipc::IpcPaths;

    use super::serve_after_daemon;

    #[tokio::test]
    async fn bind_failure_keeps_existing_token_file_untouched()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir =
            std::env::temp_dir().join(format!("ma2a-a2a-bind-fail-{}", std::process::id()));
        let _stale = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let token_file = dir.join("existing-token");
        std::fs::write(&token_file, "keep-existing")?;

        let occupied = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let listen = occupied.local_addr()?;
        let paths = IpcPaths::new(&dir)?;
        let result = serve_after_daemon(&dir, paths, (listen, Some(token_file.clone()))).await;

        let kept = std::fs::read_to_string(&token_file);
        let locks_exists = dir.join(".ma2a-a2a-locks").exists();
        let _cleanup = std::fs::remove_dir_all(&dir);

        assert!(result.is_err(), "bind to occupied address must fail");
        assert_eq!(kept?, "keep-existing");
        assert!(!locks_exists);
        Ok(())
    }
}
