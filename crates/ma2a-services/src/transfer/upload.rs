//! Upload: journaled staging file, bounded chunks, size and BLAKE3 commit, atomic publish.

use std::path::PathBuf;

use ma2a_core::{
    RequestId,
    service::{
        Channel, FrameKind, RemotePath, ServiceError, TransferAccept, TransferCommit,
        TransferResult, WriteMode,
    },
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

use super::{
    StagedFile, StagingJournal, timed_blocking,
    upload_staging::{StagingLease, acquire_permit, create, discard, finalize, run_staged},
};
use crate::{
    FrameReader, FrameWriter,
    files::{self, TempFile},
    reply::{self, STALL_DEADLINE},
    report::{OperationReport, hex, len64},
};

pub(super) struct Target {
    pub(super) root: PathBuf,
    pub(super) path: RemotePath,
    pub(super) size: u64,
    pub(super) mode: WriteMode,
    pub(super) request_id: RequestId,
}

/// Returns a fresh staging name for one upload attempt inside its destination directory.
///
/// The name carries the request ID and a random nonce, so no two attempts share it and no entry
/// already in the directory can carry it: a staging file that exists is always this attempt's.
pub(crate) fn staging_name(request_id: &RequestId) -> Result<String, ServiceError> {
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| ServiceError::Internal)?;
    Ok(format!(
        ".ma2a-upload-{}{}.part",
        hex(request_id.as_bytes()),
        hex(&nonce)
    ))
}

pub(super) async fn serve<R, W, J>(
    target: Target,
    (journal, stop): (&J, &CancellationToken),
    (reader, writer): (&mut FrameReader<R>, &mut FrameWriter<W>),
) -> OperationReport
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    J: StagingJournal + Clone + 'static,
{
    if stop.is_cancelled() {
        return reply::lost(ServiceError::Unavailable, (0, 0));
    }
    let Target {
        root,
        path,
        size,
        mode,
        request_id,
    } = target;
    #[cfg(test)]
    let hook_root = root.clone();
    #[cfg(test)]
    let open_hook_root = hook_root.clone();
    let resolved = tokio::select! {
        biased;
        () = stop.cancelled() => return reply::lost(ServiceError::Unavailable, (0, 0)),
        resolved = timed_blocking(move || {
            #[cfg(test)]
            super::hooks::run(super::hooks::Stage::Open, &open_hook_root);
            files::destination(&root, &path)
                .map(|(parent, name, existing)| (parent, name.to_owned(), existing))
        }) => resolved,
        error = reply::client_cancelled(reader) => Err(error),
    };
    let (parent, destination, existing) = match resolved {
        Ok(resolved) => resolved,
        Err(error) => return reply::reject(writer, error).await,
    };
    if mode == WriteMode::CreateNew && existing.is_some() {
        return reply::reject(writer, ServiceError::AlreadyExists).await;
    }
    let name = match staging_name(&request_id) {
        Ok(name) => name,
        Err(error) => return reply::reject(writer, error).await,
    };
    let Some(staging) = parent.path().join(&name).to_str().map(str::to_owned) else {
        return reply::reject(writer, ServiceError::InvalidPath).await;
    };
    if let Err(error) = journal.record(&staging).await {
        return reply::reject(writer, error).await;
    }
    let mut lease = StagingLease::new(
        journal.clone(),
        staging,
        #[cfg(test)]
        hook_root,
    );
    let temporary = match create(&mut lease, (reader, stop), move || {
        TempFile::create(parent, &name)
    })
    .await
    {
        Ok(temporary) => temporary,
        Err(ServiceError::Unavailable) if stop.is_cancelled() => {
            return reply::lost(ServiceError::Unavailable, (0, 0));
        }
        Err(error) => return reply::reject(writer, error).await,
    };
    receive(
        (temporary, destination, mode, size),
        (lease, stop),
        (reader, writer),
    )
    .await
}

/// One staged upload between `accept` and publication.
struct Upload<J: StagingJournal + Clone + 'static> {
    temporary: Option<StagedFile>,
    lease: StagingLease<J>,
    size: u64,
    received: u64,
    hasher: blake3::Hasher,
}

async fn receive<R, W, J>(
    (temporary, destination, mode, size): (StagedFile, String, WriteMode, u64),
    (lease, stop): (StagingLease<J>, &CancellationToken),
    (reader, writer): (&mut FrameReader<R>, &mut FrameWriter<W>),
) -> OperationReport
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    J: StagingJournal + Clone + 'static,
{
    let mut upload = Upload {
        temporary: Some(temporary),
        lease,
        size,
        received: 0,
        hasher: blake3::Hasher::new(),
    };
    let accepted = match TransferAccept::Put.encode() {
        Ok(accept) => reply::accept(writer, &accept, stop).await,
        Err(_) => Err(ServiceError::Internal),
    };
    if let Err(error) = accepted {
        discard(upload.temporary.take(), &mut upload.lease).await;
        return reply::lost(error, (0, 0));
    }
    let result = match content(&mut upload, reader, stop).await {
        Ok(_) if stop.is_cancelled() => Err(ServiceError::Unavailable),
        Ok(hash) => match upload.temporary.take().and_then(StagedFile::into_inner) {
            Some(temporary) => finalize(temporary, (destination, mode), &mut upload.lease)
                .await
                .map(|()| TransferResult::new(size, size, hash)),
            None => Err(ServiceError::Internal),
        },
        Err(error) => Err(error),
    };
    discard(upload.temporary.take(), &mut upload.lease).await;
    let received = upload.received;
    let failure = result.as_ref().err().copied();
    if matches!(failure, Some(ServiceError::Cancelled))
        || (stop.is_cancelled() && failure.is_some())
    {
        return reply::lost(failure.unwrap_or(ServiceError::Unavailable), (received, 0));
    }
    reply::outcome(
        writer,
        (TransferResult::encode_outcome(&result), failure),
        (received, 0),
    )
    .await
}

/// Receives exactly `size` bytes, `end`, and a matching commitment.
async fn content<R: AsyncRead + Unpin, J: StagingJournal + Clone + 'static>(
    upload: &mut Upload<J>,
    reader: &mut FrameReader<R>,
    stop: &CancellationToken,
) -> Result<[u8; 32], ServiceError> {
    loop {
        let frame = tokio::select! {
            biased;
            () = stop.cancelled() => return Err(ServiceError::Unavailable),
            frame = tokio::time::timeout(STALL_DEADLINE, reader.expect()) => {
                frame.map_err(|_| ServiceError::TimedOut)??
            }
        };
        match frame.kind() {
            FrameKind::Data => {
                let (Channel::Input, bytes) = frame.data()? else {
                    return Err(ServiceError::InvalidInput);
                };
                if upload.received + len64(bytes.len()) > upload.size {
                    return Err(ServiceError::TooLarge);
                }
                upload.hasher.update(bytes);
                upload.received += len64(bytes.len());
                let bytes = frame.into_payload();
                upload.temporary = Some(write_chunk(upload, bytes, stop).await?);
            }
            FrameKind::End if frame.end() == Ok(Channel::Input) => break,
            FrameKind::Cancel => return Err(ServiceError::Cancelled),
            _ => return Err(ServiceError::InvalidInput),
        }
    }
    let frame = tokio::select! {
        biased;
        () = stop.cancelled() => return Err(ServiceError::Unavailable),
        frame = tokio::time::timeout(STALL_DEADLINE, reader.expect()) => {
            frame.map_err(|_| ServiceError::TimedOut)??
        }
    };
    let commit = match frame.kind() {
        FrameKind::Control => {
            TransferCommit::decode(frame.payload()).map_err(|_| ServiceError::InvalidInput)?
        }
        FrameKind::Cancel => return Err(ServiceError::Cancelled),
        _ => return Err(ServiceError::InvalidInput),
    };
    let hash = *upload.hasher.finalize().as_bytes();
    if upload.received == upload.size && commit.hash() == hash {
        Ok(hash)
    } else {
        Err(ServiceError::IntegrityMismatch)
    }
}

async fn write_chunk<J: StagingJournal + Clone + 'static>(
    upload: &mut Upload<J>,
    bytes: Vec<u8>,
    stop: &CancellationToken,
) -> Result<StagedFile, ServiceError> {
    let deadline = tokio::time::Instant::now() + STALL_DEADLINE;
    let permit = tokio::select! {
        biased;
        () = stop.cancelled() => return Err(ServiceError::Unavailable),
        permit = acquire_permit(deadline) => permit?,
    };
    let mut temporary = upload
        .temporary
        .take()
        .and_then(StagedFile::into_inner)
        .ok_or(ServiceError::Internal)?;
    #[cfg(test)]
    let hook_root = upload.lease.hook_root.clone();
    run_staged((&mut upload.lease, permit, deadline), stop, move || {
        #[cfg(test)]
        super::hooks::run(super::hooks::Stage::Write, &hook_root);
        match temporary.write(bytes.get(1..).unwrap_or_default()) {
            Ok(()) => Ok(temporary),
            Err(error) => {
                let removed = temporary.remove();
                Err((error, removed))
            }
        }
    })
    .await
}
