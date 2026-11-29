use super::{
    IpcError, IpcPaths, UserSid, accept, authorize_server_sid, bind, connect, connect_for_user,
    directory_identity, ensure_private_dir, name, peer_disconnected, prepare,
};

#[test]
fn missing_levels_of_a_state_directory_are_created_private()
-> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-cold-start-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    let state = base.join("one").join("two").join("state");
    ensure_private_dir(&state, "state directory")?;
    // Every level made here is private, not only the last one, and a second start accepts it.
    for level in [
        base.join("one"),
        base.join("one").join("two"),
        state.clone(),
    ] {
        ma2a_store::ensure_private_directory(&level, "created level")?;
    }
    ensure_private_dir(&state, "state directory")?;
    std::fs::remove_dir_all(&base)?;
    Ok(())
}

#[test]
fn a_state_directory_off_a_drive_letter_is_refused_before_anything_is_created() {
    for path in [
        r"\\?\Volume{00000000-0000-0000-0000-000000000000}\state",
        r"\\?\GLOBALROOT\Device\Mup\server\share\state",
        r"\\server\share\state",
    ] {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_disconnected_fires_with_unread_bytes_buffered()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::AsyncBufReadExt as _;

    let base = std::env::temp_dir().join(format!("ma2a-ipc-pipe-hup-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    let state = base.join("state");
    let paths = IpcPaths::new(&state)?;
    let listener = bind(&paths)?;

    let pipe_short = format!("ma2a-{}", directory_identity(&state).to_hex());
    let script = format!(
        "try {{ \
            $p = [System.IO.Pipes.NamedPipeClientStream]::new('.', '{pipe_short}', [System.IO.Pipes.PipeDirection]::InOut, [System.IO.Pipes.PipeOptions]::Asynchronous); \
            $p.Connect(5000); \
            $b = [byte[]]::new(8192); \
            $null = $p.WriteAsync($b, 0, $b.Length).Wait(2000); \
            [Console]::Out.WriteLine('ready'); \
            [Console]::Out.Flush(); \
            $null = [Console]::In.ReadLine(); \
        }} catch {{ \
            [Console]::Error.WriteLine($_.Exception.ToString()); \
            exit 1; \
        }}"
    );
    let mut child = tokio::process::Command::new("pwsh")
        .args(["-NoProfile", "-Command", &script])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let _stdin = child.stdin.take();
    let stdout = child.stdout.take().ok_or("missing child stdout")?;
    let stderr = child.stderr.take().ok_or("missing child stderr")?;
    let mut lines = tokio::io::BufReader::new(stdout).lines();

    let accept_and_ready = async {
        let server = accept(&listener).await?;
        let line = lines.next_line().await?;
        Ok::<_, IpcError>((server, line))
    };
    let (server, line) = tokio::select! {
        res = tokio::time::timeout(std::time::Duration::from_secs(15), accept_and_ready) => res??,
        status = child.wait() => {
            use tokio::io::AsyncReadExt as _;
            let mut err = String::new();
            let mut err_reader = stderr;
            let _read = err_reader.read_to_string(&mut err).await;
            return Err(format!("pwsh exited early ({status:?}): {err}").into());
        }
    };
    assert_eq!(line.as_deref(), Some("ready"));

    let closed = {
        let mut watcher = std::pin::pin!(peer_disconnected(&server));
        let still_open =
            tokio::time::timeout(std::time::Duration::from_millis(250), &mut watcher).await;
        assert!(
            still_open.is_err(),
            "live peer process falsely reported disconnected"
        );

        child.start_kill()?;
        tokio::time::timeout(std::time::Duration::from_secs(3), &mut watcher).await
    };
    let _status = child.wait().await?;
    drop(server);
    drop(listener);
    std::fs::remove_dir_all(&base)?;
    assert!(closed.is_ok(), "terminated peer process was not detected");
    Ok(())
}

#[test]
fn long_state_path_cold_start_creates_private_state_and_runtime_dirs()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::windows::ffi::OsStrExt as _;

    let base = std::env::temp_dir().join(format!("ma2a-ipc-long-{}", std::process::id()));
    if let Ok(canon) = std::fs::canonicalize(&base) {
        let _stale = std::fs::remove_dir_all(&canon);
    }
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    let canon_base = std::fs::canonicalize(&base)?;
    let pad_len = 244_usize
        .saturating_sub(base.as_os_str().encode_wide().count())
        .max(32);
    let state = base.join("s".repeat(pad_len)).join("state");
    assert!(state.as_os_str().encode_wide().count() > 245);
    let paths = IpcPaths::new(&state)?;
    assert!(paths.runtime_dir().as_os_str().encode_wide().count() > 255);

    prepare(&paths)?;
    ma2a_store::ensure_private_directory(&state, "created long state")?;
    ma2a_store::ensure_private_directory(paths.runtime_dir(), "created long runtime")?;

    std::fs::remove_dir_all(&canon_base)?;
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
