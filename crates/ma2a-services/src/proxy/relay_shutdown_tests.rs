use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use ma2a_core::service::{Channel, EndReason, ServiceError};
use tokio::io::{AsyncWrite, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

use super::relay_streams;
use crate::{FrameReader, FrameWriter};

struct ShutdownErrorWriter {
    written: Arc<Mutex<Vec<u8>>>,
    shutdown_error: io::ErrorKind,
}

impl AsyncWrite for ShutdownErrorWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(bytes);
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Err(self.shutdown_error.into()))
    }
}

#[tokio::test]
async fn target_shutdown_not_connected_completes_while_other_errors_fail()
-> Result<(), Box<dyn std::error::Error>> {
    for (kind, expect_ok) in [
        (io::ErrorKind::NotConnected, true),
        (io::ErrorKind::BrokenPipe, false),
    ] {
        let (client, server) = tokio::io::duplex(1 << 16);
        let ((client_read, client_write), (server_read, server_write)) =
            (tokio::io::split(client), tokio::io::split(server));
        let (mut caller, mut client_reader) = (
            FrameWriter::new(client_write),
            FrameReader::new(client_read),
        );
        let (mut reader, mut writer) = (
            FrameReader::new(server_read),
            FrameWriter::new(server_write),
        );
        let (target_read, mut destination) = tokio::io::duplex(64);
        let written = Arc::new(Mutex::new(Vec::new()));
        let target_write = ShutdownErrorWriter {
            written: Arc::clone(&written),
            shutdown_error: kind,
        };
        let shutdown = CancellationToken::new();
        let relayed = tokio::spawn(async move {
            relay_streams(
                (target_read, target_write),
                (&mut reader, &mut writer),
                (Duration::from_secs(5), &shutdown),
            )
            .await
        });
        caller.data(Channel::Input, b"ping").await?;
        caller.end(Channel::Input).await?;
        caller.flush().await?;
        destination.write_all(b"pong").await?;
        destination.shutdown().await?;
        let result = relayed.await?;
        if expect_ok {
            assert_eq!(result.result, Ok(EndReason::Completed));
            assert_eq!((result.to_target, result.from_target), (4, 4));
            assert_eq!(
                *written
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                b"ping"
            );
            assert_eq!(
                client_reader.expect().await?.data()?,
                (Channel::Input, b"pong".as_slice())
            );
            assert_eq!(client_reader.expect().await?.end(), Ok(Channel::Input));
        } else {
            assert_eq!(result.result, Err(ServiceError::Unreachable));
        }
    }
    Ok(())
}
