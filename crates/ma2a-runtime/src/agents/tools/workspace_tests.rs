use super::{destination, existing};

#[test]
fn workspace_paths_never_leave_the_workspace() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-workspace-{}", std::process::id()));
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
    #[cfg(windows)]
    let expected_root = std::fs::canonicalize(&workspace)?;
    #[cfg(not(windows))]
    let expected_root = workspace.clone();
    assert!(nested.starts_with(&expected_root) && workspace.join("out/deep").is_dir());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&base, workspace.join("link"))?;
        assert!(existing(&workspace, "link/secret").is_err());
        // A link inside the workspace may not lead into a download's private directory.
        std::fs::create_dir(workspace.join(".ma2a-downloads"))?;
        std::fs::write(workspace.join(".ma2a-downloads/held"), b"z")?;
        std::os::unix::fs::symlink(".ma2a-downloads", workspace.join("alias"))?;
        assert!(existing(&workspace, "alias/held").is_err());
        std::os::unix::fs::symlink("ok.txt", workspace.join("ok-link"))?;
        assert!(existing(&workspace, "ok-link").is_ok());
        assert!(destination(&workspace, "link/new").is_err());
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

#[cfg(unix)]
#[test]
fn destination_syncs_newly_created_parent_directories_on_unix()
-> Result<(), Box<dyn std::error::Error>> {
    use super::destination_with_sync;

    let workspace = std::env::temp_dir().join(format!("ma2a-ws-sync-{}", std::process::id()));
    let _removed = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace)?;

    let mut synced = Vec::new();
    let (target, _) = destination_with_sync(&workspace, "out/deep/file.bin", &mut |dir, fd| {
        if dir == workspace {
            assert!(workspace.join("out").is_dir());
        } else if dir == workspace.join("out") {
            assert!(workspace.join("out/deep").is_dir());
        }
        synced.push(dir.to_path_buf());
        Ok(rustix::fs::fsync(fd)?)
    })
    .map_err(|error| error.message)?;
    assert_eq!(target, workspace.join("out/deep/file.bin"));
    assert_eq!(synced, vec![workspace.clone(), workspace.join("out")]);

    let failed = destination_with_sync(&workspace, "fail/nested/file.bin", &mut |dir, _| {
        if dir == workspace.join("fail") {
            Err(std::io::Error::other("injected parent dir sync failure"))
        } else {
            Ok(())
        }
    });
    let error = failed
        .err()
        .ok_or("parent sync failure must fail destination")?;
    assert_eq!(error.code, "local_io");

    std::fs::remove_dir_all(&workspace)?;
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
    #[cfg(windows)]
    let expected = std::fs::canonicalize(&workspace)?.join("nested/dir/file.bin");
    #[cfg(not(windows))]
    let expected = workspace.join("nested/dir/file.bin");
    assert_eq!(target, expected);
    assert!(workspace.join("nested/dir").is_dir());

    std::fs::remove_dir_all(&workspace)?;
    Ok(())
}

#[cfg(windows)]
#[test]
fn destination_refuses_junction_parent_and_pins_ancestors() -> Result<(), Box<dyn std::error::Error>>
{
    use super::windows::destination_with_hook;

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
    assert!(destination(&workspace, "junction/sub/out.bin").is_err());
    assert!(!outside.join("sub").exists());

    let mut rename_result = None;
    let resolved = destination_with_hook(&workspace, "a/b/out.bin", &mut |parent| {
        if parent.file_name() == Some(std::ffi::OsStr::new("a")) {
            let moved = workspace.join("a-moved");
            let attempt = std::fs::rename(parent, &moved);
            if attempt.is_ok() {
                let _ = std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .args([parent, &outside])
                    .stdout(std::process::Stdio::null())
                    .status();
            }
            rename_result = Some(attempt);
        }
        Ok(())
    });

    let escaped = outside.join("b").exists();
    let _ = std::fs::remove_dir(&junction);
    let _ = std::fs::remove_dir(workspace.join("a"));
    let _ = std::fs::remove_dir_all(&base);

    assert!(
        rename_result.is_some_and(|res| res.is_err()),
        "parent directory was not pinned during destination traversal"
    );
    assert!(resolved.is_ok(), "destination failed: {resolved:?}");
    assert!(!escaped, "destination created directory outside workspace");
    Ok(())
}

#[cfg(windows)]
fn windows_short_name(path: &std::path::Path) -> std::io::Result<Option<String>> {
    use std::os::windows::process::CommandExt as _;

    let output = std::process::Command::new("cmd")
        .env("MA2A_TARGET", path)
        .raw_arg(r#"/C for %I in ("%MA2A_TARGET%") do @echo %~snxI"#)
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "cmd short-name lookup failed: {}",
            output.status
        )));
    }
    let short = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let long = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if short.is_empty() || short.eq_ignore_ascii_case(&long) {
        Ok(None)
    } else {
        Ok(Some(short))
    }
}

#[cfg(windows)]
#[test]
fn windows_short_alias_of_private_directory_is_refused_while_ordinary_alias_works()
-> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-ws-8dot3-{}", std::process::id()));
    let _removed = std::fs::remove_dir_all(&base);
    let workspace = base.join("workspace");
    let private = workspace.join(".ma2a-downloads");
    let ordinary = workspace.join("ordinary long parent");
    let nested = workspace.join("nested");
    std::fs::create_dir_all(&private)?;
    std::fs::create_dir_all(&ordinary)?;
    std::fs::create_dir_all(&nested)?;
    std::fs::write(private.join("retained.ma2a-part"), b"retained")?;
    std::fs::write(ordinary.join("keep.txt"), b"keep")?;
    let private_file = nested.join(".ma2a-downloads");
    std::fs::write(&private_file, b"reserved-file")?;

    let short_private = windows_short_name(&private)?
        .ok_or("volume did not assign an 8.3 short name to .ma2a-downloads")?;
    let short_ordinary = windows_short_name(&ordinary)?
        .ok_or("volume did not assign an 8.3 short name to ordinary long parent")?;
    let short_private_file = windows_short_name(&private_file)?
        .ok_or("volume did not assign an 8.3 short name to nested .ma2a-downloads")?;

    assert!(destination(&workspace, &format!("{short_private}/poison")).is_err());
    assert!(destination(&workspace, &short_private).is_err());
    assert!(destination(&workspace, &format!("nested/{short_private_file}")).is_err());
    assert!(existing(&workspace, &format!("{short_private}/retained.ma2a-part")).is_err());
    assert!(destination(&workspace, ".ma2a-downloads/poison").is_err());

    assert_eq!(
        std::fs::read(private.join("retained.ma2a-part"))?,
        b"retained"
    );
    assert!(!private.join("poison").exists());
    assert_eq!(std::fs::read(&private_file)?, b"reserved-file");

    assert!(destination(&workspace, &format!("{short_ordinary}/new.txt")).is_ok());
    assert!(existing(&workspace, &format!("{short_ordinary}/keep.txt")).is_ok());

    std::fs::remove_dir_all(&base)?;
    Ok(())
}

#[path = "workspace_name_tests.rs"]
mod name_tests;
