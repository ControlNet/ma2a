use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use tokio::io::AsyncWriteExt as _;

use super::Partial;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> io::Result<Self> {
        let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ma2a-publish-win-{label}-{}-{id}",
            std::process::id()
        ));
        let _removed = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _removed = fs::remove_dir_all(&self.0);
    }
}

fn probe_short_name(dir: &Path, long_name: &str) -> io::Result<String> {
    use std::os::windows::process::CommandExt as _;

    let probe = dir.join(long_name);
    fs::write(&probe, b"probe")?;
    let output = std::process::Command::new("cmd")
        .env("MA2A_TARGET", &probe)
        .raw_arg(r#"/C for %I in ("%MA2A_TARGET%") do @echo %~snxI"#)
        .output()?;
    fs::remove_file(&probe)?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "cmd short-name lookup failed: {}",
            output.status
        )));
    }
    let short = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if short.is_empty() || short.eq_ignore_ascii_case(long_name) {
        return Err(io::Error::other(format!(
            "volume did not assign an 8.3 short name to {long_name}"
        )));
    }
    Ok(short)
}

#[tokio::test]
async fn late_short_alias_during_replace_publish_is_refused_without_overwriting() -> TestResult {
    for (label, long_name) in [
        ("ordinary", "report-long-name.txt"),
        (
            "staging",
            ".ma2a-upload-00112233445566778899aabbccddeeff.part",
        ),
    ] {
        let dir = TempDir::new(label)?;
        let short_name = probe_short_name(dir.path(), long_name)?;
        let short_path = dir.path().join(&short_name);
        let long_path = dir.path().join(long_name);

        let mut partial = Partial::open(&short_path, "peer docs:/file", false).await?;
        partial.sink().0.write_all(b"download-payload").await?;

        let late_target = long_path.clone();
        let published = partial
            .finish_with_before_publish_hook(true, move || {
                let _written = fs::write(&late_target, b"unleased-keep");
            })
            .await;

        assert_eq!(
            published.err().map(|error| error.kind()),
            Some(ErrorKind::WouldBlock),
            "{label}: late 8.3 alias ({short_name} -> {long_name}) must be refused on replace"
        );
        assert_eq!(
            fs::read(&long_path)?,
            b"unleased-keep",
            "{label}: late file taking the 8.3 alias must not be overwritten"
        );
    }
    Ok(())
}

#[tokio::test]
async fn late_unicode_case_variant_during_replace_publish_succeeds() -> TestResult {
    let dir = TempDir::new("unicode-replace")?;
    let lower = dir.path().join("caf\u{00e9}.txt");
    let upper = dir.path().join("CAF\u{00c9}.txt");

    let mut partial = Partial::open(&lower, "peer docs:/cafe", false).await?;
    partial.sink().0.write_all(b"new-cafe").await?;

    let late_upper = upper.clone();
    partial
        .finish_with_before_publish_hook(true, move || {
            let _written = fs::write(&late_upper, b"old-cafe");
        })
        .await?;

    assert_eq!(fs::read(&lower)?, b"new-cafe");
    Ok(())
}

#[tokio::test]
async fn post_validation_alias_swap_cannot_overwrite_late_file_on_replace() -> TestResult {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let dir = TempDir::new("f03-post-validate")?;
    let long_name = "report-long-name.txt";
    let short_name = probe_short_name(dir.path(), long_name)?;
    let short_path = dir.path().join(&short_name);
    let long_path = dir.path().join(long_name);
    fs::write(&short_path, b"old-short")?;

    let mut partial = Partial::open(&short_path, "peer docs:/file", false).await?;
    partial.sink().0.write_all(b"download-payload").await?;

    let canon_dir = fs::canonicalize(dir.path())?;
    let unlink_blocked = Arc::new(AtomicBool::new(false));
    let unlink_blocked_hook = Arc::clone(&unlink_blocked);
    let swap_short = short_path.clone();
    let swap_long = long_path.clone();
    let _hook = super::end::windows_test_hooks::on_after_validation(&canon_dir, move || {
        if fs::remove_file(&swap_short).is_err() {
            unlink_blocked_hook.store(true, Ordering::Release);
        }
        let _written = fs::write(&swap_long, b"unleased-keep");
    });

    partial.finish(true).await?;
    assert!(
        unlink_blocked.load(Ordering::Acquire),
        "verified destination handle must prevent concurrent unlink during replace"
    );
    assert_eq!(fs::read(&short_path)?, b"download-payload");
    assert_eq!(fs::read(&long_path)?, b"unleased-keep");

    // Even when a late long-named file claims the freed short alias right after the old entry is
    // displaced to backup, finish(true) retries, refuses with WouldBlock, and preserves it.
    let moved_dir = TempDir::new("f03-after-moved")?;
    let moved_short_name = probe_short_name(moved_dir.path(), long_name)?;
    let moved_short = moved_dir.path().join(&moved_short_name);
    let moved_long = moved_dir.path().join(long_name);
    fs::write(&moved_short, b"old-short-2")?;

    let mut partial = Partial::open(&moved_short, "peer docs:/file", false).await?;
    partial.sink().0.write_all(b"download-payload-2").await?;
    let canon_moved = fs::canonicalize(moved_dir.path())?;
    let late_long = moved_long.clone();
    let _hook = super::end::windows_test_hooks::on_after_target_moved(&canon_moved, move || {
        let _written = fs::write(&late_long, b"late-unleased");
    });
    let published = partial.finish(true).await;
    assert_eq!(
        published.err().map(|error| error.kind()),
        Some(ErrorKind::WouldBlock)
    );
    assert_eq!(fs::read(&moved_long)?, b"late-unleased");
    Ok(())
}

#[tokio::test]
async fn finish_no_replace_colliding_with_directory_or_read_only_returns_already_exists()
-> TestResult {
    for (label, deny_parent_write) in [("dir", false), ("readonly", false), ("deny-parent", true)] {
        let dir = TempDir::new(&format!("f03-noreplace-{label}"))?;
        let target = dir.path().join("target.txt");
        let mut partial = Partial::open(&target, "peer docs:/file", false).await?;
        partial.sink().0.write_all(b"payload").await?;

        let late = target.clone();
        let parent_for_hook = dir.path().to_path_buf();
        let published = partial
            .finish_with_before_publish_hook(false, move || {
                if label == "dir" {
                    let _created = fs::create_dir(&late);
                } else {
                    let _written = fs::write(&late, b"keep");
                    if let Ok(mut perms) = fs::metadata(&late).map(|m| m.permissions()) {
                        perms.set_readonly(true);
                        let _set = fs::set_permissions(&late, perms);
                    }
                    if deny_parent_write {
                        let _status = std::process::Command::new("icacls")
                            .arg(&parent_for_hook)
                            .args(["/deny", "*S-1-1-0:(WD)"])
                            .stdout(std::process::Stdio::null())
                            .status();
                    }
                }
            })
            .await;

        if deny_parent_write {
            let _status = std::process::Command::new("icacls")
                .arg(dir.path())
                .args(["/remove:d", "*S-1-1-0"])
                .stdout(std::process::Stdio::null())
                .status();
        }
        if label != "dir"
            && let Ok(mut perms) = fs::metadata(&target).map(|m| m.permissions())
        {
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "Windows-only test clears read-only attribute for temp cleanup"
            )]
            perms.set_readonly(false);
            let _set = fs::set_permissions(&target, perms);
        }
        assert_eq!(
            published.err().map(|error| error.kind()),
            Some(ErrorKind::AlreadyExists),
            "{label}: finish(false) colliding with existing entry must report AlreadyExists"
        );
    }
    Ok(())
}

#[tokio::test]
async fn finish_colliding_with_reserved_downloads_alias_returns_invalid_input() -> TestResult {
    use std::os::windows::process::CommandExt as _;

    for replace in [true, false] {
        let dir = TempDir::new(&format!("f03-reserved-{replace}"))?;
        let other = dir.path().join("other.txt");
        let mut partial = Partial::open(&other, "peer docs:/file", false).await?;
        partial.sink().0.write_all(b"payload").await?;

        let private = dir.path().join(super::PRIVATE_DIRECTORY);
        let output = std::process::Command::new("cmd")
            .env("MA2A_TARGET", &private)
            .raw_arg(r#"/C for %I in ("%MA2A_TARGET%") do @echo %~snxI"#)
            .output()?;
        assert!(output.status.success());
        let downloads_short = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        assert!(!downloads_short.is_empty());

        let (helpers, lease) = super::take_held(&partial.held)?;
        drop(partial.file);
        let result = super::end::windows_publish_for_test(
            (&helpers, &lease),
            (&partial.part, std::ffi::OsStr::new(&downloads_short)),
            replace,
        );
        lease.release(&helpers.locks);
        helpers.tidy();
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(ErrorKind::InvalidInput),
            "replace={replace}: colliding reserved .ma2a-downloads alias ({downloads_short}) must return InvalidInput"
        );
    }
    Ok(())
}
