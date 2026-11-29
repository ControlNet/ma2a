//! Unit tests for Transfer upload publication cleanup and journal retention.

use std::{fs, path::Path};

use ma2a_core::service::{
    Channel, FrameKind, RemotePath, TransferCommit, TransferRequest, TransferResource,
    TransferResult, WriteMode,
};

use super::super::test_support::{
    RecordingJournal, TEST_LOCK, TempDir, TestResult, spawn_transfer_with_journal,
    wait_all_permits_free,
};
use crate::{files::TempFile, report::OperationEnd};

#[tokio::test]
async fn publish_keeps_journal_when_staging_unlink_fails_after_hard_link() -> TestResult {
    let _guard = TEST_LOCK.lock().await;
    for (label, mode) in [
        ("create-new", WriteMode::CreateNew),
        ("replace-absent", WriteMode::Replace),
    ] {
        let root = TempDir::new(&format!("unlink-fail-{label}"))?;
        let _fail_unlink = TempFile::fail_next_staging_unlink(root.path());
        let journal = RecordingJournal::default();
        let payload = b"published-bytes";
        let request = TransferRequest::Put(
            TransferResource::File(RemotePath::parse("docs:/out.bin")?),
            u64::try_from(payload.len())?,
            mode,
        );
        let ((mut reader, mut writer), server) =
            spawn_transfer_with_journal(root.path(), request, journal.clone())?;

        assert_eq!(reader.expect().await?.kind(), FrameKind::Accept);
        writer.data(Channel::Input, payload).await?;
        writer.end(Channel::Input).await?;
        let hash = *blake3::hash(payload).as_bytes();
        writer
            .frame(FrameKind::Control, &TransferCommit::new(hash).encode()?)
            .await?;
        writer.flush().await?;

        let frame = reader.expect().await?;
        assert_eq!(frame.kind(), FrameKind::Outcome);
        assert_eq!(
            TransferResult::decode_outcome(frame.payload())
                .map_err(|error| format!("{error:?}"))?
                .map_err(|error| format!("{error:?}"))?
                .hash,
            hash
        );
        assert_eq!(server.await?.end, OperationEnd::Completed);

        let destination = root.path().join("out.bin");
        assert_eq!(fs::read(&destination)?, payload);

        let staging = journal
            .events()
            .first()
            .ok_or("missing journal record")?
            .1
            .clone();
        assert!(
            Path::new(&staging).exists(),
            "mode={mode:?}: staging link should remain after injected unlink failure"
        );
        assert_eq!(
            journal.events(),
            [("record", staging.clone(), false)],
            "mode={mode:?}: journal row must stay for recovery when staging unlink fails"
        );

        // Startup recovery removes the recorded staging link; the published destination survives.
        fs::remove_file(&staging)?;
        assert!(!Path::new(&staging).exists());
        assert_eq!(fs::read(&destination)?, payload);
        wait_all_permits_free();
    }
    Ok(())
}
