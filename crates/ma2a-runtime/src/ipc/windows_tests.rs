use super::{
    IpcError, IpcPaths, UserSid, accept, authorize_server_sid, bind, connect, connect_for_user,
    ensure_private_dir, name, prepare,
};

#[test]
fn missing_levels_of_a_state_directory_are_created_private()
-> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-cold-start-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    let state = base.join("one").join("two").join("state");
    ensure_private_dir(&state, "state directory")?;
    ma2a_store::ensure_private_directory(&state, "created state")?;
    ensure_private_dir(&state, "state directory")?;
    std::fs::remove_dir_all(&base)?;
    Ok(())
}

#[test]
fn a_unc_state_directory_is_refused_before_anything_is_created() {
    for path in [r"\\server\share\state", r"\\?\UNC\server\share\state"] {
        let result = ensure_private_dir(std::path::Path::new(path), "state directory");
        assert!(
            matches!(result, Err(IpcError::InvalidPath)),
            "{path}: {result:?}"
        );
    }
}

#[test]
fn every_spelling_of_one_state_directory_names_one_pipe() -> Result<(), Box<dyn std::error::Error>>
{
    let base = std::env::temp_dir().join(format!("ma2a-pipe-name-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    let state = base.join("State");
    std::fs::create_dir_all(&state)?;
    let spelled = state.to_string_lossy().into_owned();
    let named = |path: String| name(&IpcPaths::new(path)?);

    let pipe_name = named(spelled.clone())?;
    assert_eq!(named(spelled.to_lowercase())?, pipe_name);
    assert_eq!(named(format!("{spelled}\\"))?, pipe_name);
    assert_eq!(named(spelled.replace('\\', "/"))?, pipe_name);
    std::fs::remove_dir_all(&base)?;
    Ok(())
}

#[test]
fn prepare_rejects_non_private_or_junction_state_dir_before_creating_runtime_dir()
-> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-ipc-reject-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    let (shared, target, junction) = (
        base.join("shared"),
        base.join("private"),
        base.join("junction"),
    );
    std::fs::create_dir_all(&shared)?;
    std::fs::create_dir(&target)?;
    ma2a_store::protect_private_directory(&target, "private target")?;
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([&junction, &target])
        .stdout(std::process::Stdio::null())
        .status()?;
    assert!(status.success(), "mklink /J failed: {status}");

    let shared_result = prepare(&IpcPaths::new(&shared)?);
    let junction_result = prepare(&IpcPaths::new(&junction)?);
    let (shared_rt, junction_rt) = (
        shared.join("run-v1").exists(),
        target.join("run-v1").exists(),
    );
    std::fs::remove_dir(&junction)?;
    std::fs::remove_dir_all(&base)?;

    assert!(
        matches!(shared_result, Err(IpcError::UnauthorizedPeer)),
        "{shared_result:?}"
    );
    assert!(
        matches!(junction_result, Err(IpcError::UnauthorizedPeer)),
        "{junction_result:?}"
    );
    assert!(!shared_rt && !junction_rt);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_authenticates_server_user_sid() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-ipc-srv-sid-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    let state = base.join("state");
    let paths = IpcPaths::new(&state)?;
    let listener = bind(&paths)?;
    let acceptor = tokio::spawn(async move {
        while let Ok(stream) = accept(&listener).await {
            drop(stream);
        }
    });

    // Connecting to our own user's listener passes server SID authentication.
    let same_user = connect(&paths).await;
    drop(same_user?);

    // Connecting with a different expected SID rejects the real server pipe with UnauthorizedPeer.
    let foreign_sid = UserSid::from_bytes(vec![
        1, 5, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 233, 3, 0, 0,
    ])?;
    let mismatch = connect_for_user(&paths, &foreign_sid).await;

    // Failure to query the server process or token also fails closed with UnauthorizedPeer.
    let lookup_failed = authorize_server_sid(
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        &foreign_sid,
    );

    acceptor.abort();
    let _aborted = acceptor.await;
    std::fs::remove_dir_all(&base)?;
    assert!(
        matches!(mismatch, Err(IpcError::UnauthorizedPeer)),
        "expected UnauthorizedPeer for mismatched server SID, got: {mismatch:?}"
    );
    assert!(
        matches!(lookup_failed, Err(IpcError::UnauthorizedPeer)),
        "expected UnauthorizedPeer when server SID query fails, got: {lookup_failed:?}"
    );
    Ok(())
}
