use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use ma2a_core::service::{Channel, EMPTY_ACCEPT, EndReason, FrameKind, ProxyResult};
use tokio::io::AsyncWrite;

use super::super::run;
use crate::{FrameReader, FrameWriter, client::ClientError};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct ShutdownErrorSink {
    written: Arc<Mutex<Vec<u8>>>,
    shutdown_error: io::ErrorKind,
}

impl AsyncWrite for ShutdownErrorSink {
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

async fn run_with_shutdown_error(
    shutdown_error: io::ErrorKind,
) -> TestResult<(Result<ProxyResult, ClientError>, Vec<u8>)> {
    let (client_stream, target_stream) = tokio::io::duplex(1 << 16);
    let ((client_read, client_write), (target_read, target_write)) = (
        tokio::io::split(client_stream),
        tokio::io::split(target_stream),
    );
    let (mut reader, mut writer) = (
        FrameReader::new(client_read),
        FrameWriter::new(client_write),
    );
    let (mut target_reader, mut target_writer) = (
        FrameReader::new(target_read),
        FrameWriter::new(target_write),
    );
    let written = Arc::new(Mutex::new(Vec::new()));
    let local_write = ShutdownErrorSink {
        written: Arc::clone(&written),
        shutdown_error,
    };

    let target = async {
        target_writer
            .frame(FrameKind::Accept, &EMPTY_ACCEPT)
            .await?;
        target_writer.flush().await?;
        assert_eq!(
            target_reader.expect().await?.data()?,
            (Channel::Input, b"hello".as_slice())
        );
        assert_eq!(target_reader.expect().await?.end(), Ok(Channel::Input));
        target_writer.data(Channel::Input, b"world").await?;
        target_writer.end(Channel::Input).await?;
        if shutdown_error == io::ErrorKind::NotConnected {
            let outcome = ProxyResult::encode_outcome(&Ok(ProxyResult::new(
                EndReason::Completed,
                (5, 5),
                1,
            )))?;
            target_writer.frame(FrameKind::Outcome, &outcome).await?;
        } else {
            assert_eq!(target_reader.expect().await?.kind(), FrameKind::Cancel);
            let outcome = ProxyResult::encode_outcome(&Ok(ProxyResult::new(
                EndReason::Cancelled,
                (5, 5),
                1,
            )))?;
            target_writer.frame(FrameKind::Outcome, &outcome).await?;
        }
        target_writer.flush().await?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };

    let caller = run(
        (&mut reader, &mut writer),
        (&b"hello"[..], local_write),
        (Duration::from_secs(5), std::future::pending()),
    );
    let (result, scripted) = tokio::join!(caller, target);
    scripted?;
    let bytes = written
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    Ok((result, bytes))
}

#[tokio::test]
async fn local_shutdown_not_connected_completes_while_other_errors_fail() -> TestResult {
    let (result, bytes) = run_with_shutdown_error(io::ErrorKind::NotConnected).await?;
    let proxy = result?;
    assert_eq!(proxy.reason, EndReason::Completed);
    assert_eq!((proxy.bytes_to_target, proxy.bytes_from_target), (5, 5));
    assert_eq!(bytes, b"world");

    let (result, _) = run_with_shutdown_error(io::ErrorKind::BrokenPipe).await?;
    assert!(
        matches!(result, Err(ClientError::Local(ref error)) if error.kind() == io::ErrorKind::BrokenPipe),
        "{result:?}"
    );
    Ok(())
}
