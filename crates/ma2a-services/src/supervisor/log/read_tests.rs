use super::super::{LogWriter, MAX_RECORD_LEN, name, read};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const MIB: u64 = 1_048_576;

struct TempDirectory(std::path::PathBuf);

impl TempDirectory {
    fn new(label: &str) -> std::io::Result<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
        let name = format!("ma2a-log-{label}-{:016x}", u64::from_le_bytes(nonce));
        Ok(Self(std::env::temp_dir().join(name)))
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

struct RestorePermissions(std::path::PathBuf);

impl Drop for RestorePermissions {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _restored = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o600));
    }
}

#[test]
fn unreadable_next_segment_returns_collected_prefix_and_fails_at_boundary() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    use ma2a_core::service::Channel;

    if rustix::process::getuid().is_root() {
        return Ok(());
    }

    // Given: two rotated segments where the second segment has no read permission.
    let root = TempDirectory::new("unreadable-next-segment")?;
    std::fs::create_dir_all(&root.0)?;
    let log_dir = root.0.join("log");
    let mut writer = LogWriter::create(&log_dir, 16 * MIB)?;
    let chunk = vec![b'a'; usize::try_from(MAX_RECORD_LEN)?];
    let second = loop {
        let before = writer.window().end;
        writer.append(Channel::Output, &chunk)?;
        if before > 0 && log_dir.join(name(before)).exists() {
            break before;
        }
    };
    writer.sync()?;
    let segment1 = log_dir.join(name(second));
    std::fs::set_permissions(&segment1, std::fs::Permissions::from_mode(0o000))?;
    let _restore = RestorePermissions(segment1);

    // When: reading within one batch of the end of segment 0.
    let prefix = read(&log_dir, second - 16, 262_144)?;

    // Then: the collected prefix from segment 0 is returned up to the segment boundary.
    assert_eq!(
        (prefix.start, prefix.truncated, prefix.next),
        (second - 16, false, second)
    );
    assert_eq!(prefix.records, vec![(Channel::Output, vec![b'a'; 16])]);

    // And: starting a read at the unreadable segment boundary surfaces the I/O error.
    let boundary_err = read(&log_dir, second, 262_144).unwrap_err();
    assert_eq!(boundary_err.kind(), std::io::ErrorKind::PermissionDenied);
    Ok(())
}
