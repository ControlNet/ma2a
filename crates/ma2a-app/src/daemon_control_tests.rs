use super::{MAX_RETRY_MILLIS, retry_delay};
use std::time::Duration;

#[test]
fn retry_delay_grows_and_stays_bounded() {
    // Given
    let expected = [5, 10, 20, 40, 80, 80, 80];

    // When
    let observed = (0..7).map(retry_delay).collect::<Vec<_>>();

    // Then
    assert_eq!(observed, expected.map(Duration::from_millis));
    assert!(
        observed
            .into_iter()
            .all(|delay| delay <= Duration::from_millis(MAX_RETRY_MILLIS))
    );
}

#[cfg(unix)]
#[test]
fn open_lock_refuses_symlinks_without_touching_target() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-lock-nofollow-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    let target = base.join("victim");
    let link = base.join("daemon.lock");
    std::os::unix::fs::symlink(&target, &link)?;

    let opened = super::open_lock(&link);
    let written = super::open_runtime_write(&link);
    let read = super::open_runtime_read(&link);
    let created_target = target.exists();
    std::fs::remove_dir_all(&base)?;

    assert!(opened.is_err(), "open_lock followed symlink");
    assert!(written.is_err(), "open_runtime_write followed symlink");
    assert!(read.is_err(), "open_runtime_read followed symlink");
    assert!(!created_target, "open_lock created symlink target");
    Ok(())
}

#[cfg(windows)]
#[test]
fn open_lock_refuses_symlinks_without_touching_target() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-lock-nofollow-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    let missing_target = base.join("victim-missing");
    let link_missing = base.join("daemon.lock");
    std::os::windows::fs::symlink_file(&missing_target, &link_missing)?;

    let existing_target = base.join("victim-existing");
    std::fs::write(&existing_target, "keep")?;
    let link_existing = base.join("daemon.json");
    std::os::windows::fs::symlink_file(&existing_target, &link_existing)?;

    let dir_target = base.join("dir-target");
    std::fs::create_dir(&dir_target)?;
    let junction = base.join("junction");
    let mklink = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([&junction, &dir_target])
        .stdout(std::process::Stdio::null())
        .status()?;
    assert!(mklink.success(), "mklink /J failed: {mklink}");

    let opened = super::open_lock(&link_missing);
    let written = super::open_runtime_write(&link_existing);
    let read = super::open_runtime_read(&link_existing);
    let j_opened = super::open_lock(&junction);
    let j_written = super::open_runtime_write(&junction);
    let j_read = super::open_runtime_read(&junction);

    let created_missing = missing_target.exists();
    let existing_after = std::fs::read_to_string(&existing_target)?;
    std::fs::remove_dir(&junction)?;
    std::fs::remove_dir_all(&base)?;

    assert!(opened.is_err(), "open_lock followed symlink");
    assert!(written.is_err(), "open_runtime_write followed symlink");
    assert!(read.is_err(), "open_runtime_read followed symlink");
    assert!(j_opened.is_err(), "open_lock accepted junction");
    assert!(j_written.is_err(), "open_runtime_write accepted junction");
    assert!(j_read.is_err(), "open_runtime_read accepted junction");
    assert!(!created_missing, "open_lock created symlink target");
    assert_eq!(
        existing_after, "keep",
        "open_runtime_write truncated symlink target"
    );
    Ok(())
}

#[cfg(windows)]
#[tokio::test(flavor = "current_thread")]
async fn classify_refuses_junction_and_non_private_runtime_dir()
-> Result<(), Box<dyn std::error::Error>> {
    use ma2a_runtime::ipc::{IpcError, IpcPaths};

    let base = std::env::temp_dir().join(format!("ma2a-classify-win-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;

    let state_junction = base.join("state-junction");
    ma2a_store::ensure_private_directory(&state_junction, "state")?;
    let private_target = base.join("private-target");
    ma2a_store::ensure_private_directory(&private_target, "target")?;
    let junction = state_junction.join("run-v1");
    let mklink = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([&junction, &private_target])
        .stdout(std::process::Stdio::null())
        .status()?;
    assert!(mklink.success(), "mklink /J failed: {mklink}");

    let state_shared = base.join("state-shared");
    std::fs::create_dir_all(state_shared.join("run-v1"))?;

    let state_ok = base.join("state-ok");
    IpcPaths::new(&state_ok)?.prepare()?;

    let junction_res = super::classify(&IpcPaths::new(&state_junction)?).await;
    let shared_res = super::classify(&IpcPaths::new(&state_shared)?).await;
    let ok_res = super::classify(&IpcPaths::new(&state_ok)?).await;
    let target_touched = private_target.join("daemon.lock").exists();
    let shared_touched = state_shared.join("run-v1").join("daemon.lock").exists();

    std::fs::remove_dir(&junction)?;
    std::fs::remove_dir_all(&base)?;

    assert!(
        matches!(
            junction_res,
            Err(crate::AppError::Ipc(IpcError::UnauthorizedPeer))
        ),
        "expected UnauthorizedPeer for junction run-v1, got: {junction_res:?}"
    );
    assert!(
        matches!(
            shared_res,
            Err(crate::AppError::Ipc(IpcError::UnauthorizedPeer))
        ),
        "expected UnauthorizedPeer for non-private run-v1, got: {shared_res:?}"
    );
    assert!(
        matches!(ok_res, Ok(super::DaemonState::Absent)),
        "expected Absent for valid private run-v1, got: {ok_res:?}"
    );
    assert!(
        !target_touched,
        "classify created daemon.lock through junction"
    );
    assert!(
        !shared_touched,
        "classify created daemon.lock inside shared run-v1"
    );
    Ok(())
}
