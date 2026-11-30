use super::{destination, existing};

#[test]
fn workspace_paths_never_leave_the_workspace() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-workspace-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&workspace)?;
    std::fs::write(base.join("secret"), b"x")?;
    std::fs::write(workspace.join("ok.txt"), b"y")?;
    for escaping in [
        "../secret",
        "/etc/passwd",
        "",
        ".",
        "a/../../secret",
        "a\\b",
        "report.txt:stream",
        "trailing.",
        "trailing ",
        ".ma2a-downloads/part",
        "sub/.MA2A-DOWNLOADS/part",
        "CON",
        "nul.txt",
        "sub/COM1.log",
        "COM\u{b9}",
        "sub/lpt\u{b3}.txt",
    ] {
        assert!(existing(&workspace, escaping).is_err(), "{escaping}");
        assert!(destination(&workspace, escaping).is_err(), "{escaping}");
    }
    assert!(existing(&workspace, "ok.txt").is_ok());
    let nested = destination(&workspace, "out/deep/file.bin")?;
    let expected_root = std::fs::canonicalize(&workspace)?;
    assert!(nested.starts_with(&expected_root) && workspace.join("out/deep").is_dir());
    assert!(destination(&workspace, "out").is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&base, workspace.join("link"))?;
        assert!(existing(&workspace, "link/secret").is_err());
        // A link inside the workspace may not lead into a download's private directory.
        std::fs::create_dir(workspace.join(".ma2a-downloads"))?;
        std::fs::write(workspace.join(".ma2a-downloads/held"), b"z")?;
        std::os::unix::fs::symlink(".ma2a-downloads", workspace.join("alias"))?;
        assert!(existing(&workspace, "alias/held").is_err());
        assert!(destination(&workspace, "alias/new").is_err());
        std::os::unix::fs::symlink("ok.txt", workspace.join("ok-link"))?;
        assert!(existing(&workspace, "ok-link").is_ok());
        assert!(destination(&workspace, "link/new").is_err());
        assert!(destination(&workspace, "link/sub/new").is_err());
        assert!(!base.join("sub").exists());
        // A FIFO would block the reader forever; directories are not files either.
        let made = std::process::Command::new("mkfifo")
            .arg(workspace.join("pipe"))
            .status()?;
        assert!(made.success());
        assert!(existing(&workspace, "pipe").is_err());
        assert!(existing(&workspace, "out").is_err());
    }
    std::fs::remove_dir_all(&base)?;
    Ok(())
}

#[test]
fn concurrent_destinations_share_a_new_directory() -> Result<(), Box<dyn std::error::Error>> {
    // Given: calls that each create a file below the same directory, not there yet.
    let workspace = std::env::temp_dir().join(format!("ma2a-shared-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace)?;
    let barrier = std::sync::Barrier::new(8);

    // When: they resolve their destinations at the same moment, round after round.
    let failures = std::thread::scope(|scope| {
        let calls: Vec<_> = (0..8)
            .map(|call| {
                let (workspace, barrier) = (&workspace, &barrier);
                scope.spawn(move || {
                    (0..100)
                        .filter(|round| {
                            barrier.wait();
                            destination(workspace, &format!("r{round}/s/f{call}")).is_err()
                        })
                        .count()
                })
            })
            .collect();
        calls
            .into_iter()
            .map(|call| call.join().unwrap_or(usize::MAX))
            .sum::<usize>()
    });

    // Then: whoever creates the directory first, every call gets its destination.
    std::fs::remove_dir_all(&workspace)?;
    assert_eq!(failures, 0);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn prepare_destination_creates_nested_parents_on_blocking_worker()
-> Result<(), Box<dyn std::error::Error>> {
    use super::prepare_destination;

    let workspace = std::env::temp_dir().join(format!("ma2a-ws-prep-{}", std::process::id()));
    let _removed = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace)?;

    let target = prepare_destination(&workspace, "nested/dir/file.bin")
        .await
        .map_err(|error| error.message)?;
    let expected = std::fs::canonicalize(&workspace)?.join("nested/dir/file.bin");
    assert_eq!(target, expected);
    assert!(workspace.join("nested/dir").is_dir());

    std::fs::remove_dir_all(&workspace)?;
    Ok(())
}

#[cfg(windows)]
#[test]
fn destination_refuses_junction_parent() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-ws-win-{}", std::process::id()));
    let _removed = std::fs::remove_dir_all(&base);
    let workspace = base.join("workspace");
    let outside = base.join("outside");
    std::fs::create_dir_all(&workspace)?;
    std::fs::create_dir_all(&outside)?;

    let junction = workspace.join("junction");
    let mklink = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([&junction, &outside])
        .stdout(std::process::Stdio::null())
        .status()?;
    assert!(mklink.success(), "mklink /J failed: {mklink}");
    let refused = destination(&workspace, "junction/sub/out.bin");
    let escaped = outside.join("sub").exists();

    let _ = std::fs::remove_dir(&junction);
    let _ = std::fs::remove_dir_all(&base);

    assert!(refused.is_err());
    assert!(!escaped, "destination created directory outside workspace");
    Ok(())
}

#[path = "workspace_name_tests.rs"]
mod name_tests;
