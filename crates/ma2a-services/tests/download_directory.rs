//! Where a download may keep its helper files: never in a directory another account can enter,
//! never under its own destination's name, and never shared by destinations a case-sensitive
//! file system keeps apart.

#[path = "support/host.rs"]
mod support;

use std::io::ErrorKind;

use ma2a_core::service::ContentIdentity;
use ma2a_services::client::resume::{PRIVATE_DIRECTORY, Partial, partial_path};
use support::{TempRoot, TestResult};
use tokio::io::AsyncWriteExt as _;

#[tokio::test]
async fn an_existing_directory_others_can_enter_is_not_used() -> TestResult {
    // Given: the operator's own directory with the private directory's name, open to others:
    // on Windows a directory made plainly inherits its parent's entries.
    let local = TempRoot::new("download-open-directory")?;
    let directory = local.path().join(PRIVATE_DIRECTORY);
    std::fs::create_dir(&directory)?;
    #[cfg(unix)]
    std::fs::set_permissions(
        &directory,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )?;

    // When
    let opened = Partial::open(&local.path().join("report"), "peer docs:/file", false).await;

    // Then: the download is refused, and the directory stays in place, as it was.
    assert_eq!(
        opened.err().map(|error| error.kind()),
        Some(ErrorKind::AlreadyExists)
    );
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&directory)?.permissions())
            & 0o777,
        0o755
    );
    assert_eq!(std::fs::read_dir(&directory)?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn a_destination_named_like_the_private_directory_is_refused_up_front() -> TestResult {
    // Given: an empty directory.
    let local = TempRoot::new("download-reserved-name")?;
    for name in [PRIVATE_DIRECTORY, ".MA2A-Downloads"] {
        let destination = local.path().join(name);

        // When
        let opened = Partial::open(&destination, "peer docs:/file", false).await;

        // Then: refused before anything is created.
        assert_eq!(
            opened.err().map(|error| error.kind()),
            Some(ErrorKind::InvalidInput)
        );
        assert_eq!(std::fs::read_dir(local.path())?.count(), 0, "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn destinations_differing_only_in_case_keep_their_own_progress() -> TestResult {
    // Given: a download to `report` interrupted after a prefix.
    let local = TempRoot::new("download-case")?;
    let (lower, upper) = (local.path().join("report"), local.path().join("REPORT"));
    assert_ne!(partial_path(&lower)?, partial_path(&upper)?);
    let mut first = Partial::open(&lower, "peer docs:/report", true).await?;
    first.begin(ContentIdentity::new(100, 1)).await?;
    first.sink().0.write_all(b"prefix").await?;
    first.sink().0.flush().await?;
    drop(first);

    // When: a fresh download to `REPORT` runs to completion meanwhile.
    let mut other = Partial::open(&upper, "peer docs:/other", false).await?;
    other.sink().0.write_all(b"other").await?;
    other.finish(true).await?;

    // Then: `report` still resumes from its own prefix.
    let resumed = Partial::open(&lower, "peer docs:/report", true).await?;
    assert_eq!(resumed.offset(), 6);
    resumed.discard().await?;
    Ok(())
}

/// Whether the file system holding `directory` names one file by two spellings that differ
/// only in ASCII case.
fn case_insensitive(directory: &std::path::Path) -> std::io::Result<bool> {
    std::fs::write(directory.join("case-probe"), b"")?;
    let insensitive = directory.join("CASE-PROBE").exists();
    std::fs::remove_file(directory.join("case-probe"))?;
    Ok(insensitive)
}

#[tokio::test]
async fn one_destination_has_one_writer_by_any_spelling_the_volume_accepts() -> TestResult {
    // Given: a download to `report` in progress.
    let local = TempRoot::new("download-case-lease")?;
    let held = Partial::open(&local.path().join("report"), "peer docs:/report", false).await?;

    // When: another spelling starts.
    let other = Partial::open(&local.path().join("Report"), "peer docs:/report", false).await;

    // Then: where the volume names one file by both, it waits for the first; where they are
    // two files, it is a download of its own.
    if case_insensitive(local.path())? {
        assert_eq!(
            other.err().map(|error| error.kind()),
            Some(ErrorKind::WouldBlock)
        );
    } else {
        other?.discard().await?;
    }
    held.discard().await?;
    Ok(())
}

#[tokio::test]
async fn a_private_directory_an_operator_made_is_kept() -> TestResult {
    // Given: the operator's own private directory, made before any download.
    let local = TempRoot::new("download-operator-directory")?;
    let directory = local.path().join(PRIVATE_DIRECTORY);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&directory)?;
    #[cfg(windows)]
    ma2a_services::windows_files::create_protected_dir(&directory)?;

    // When: one download completes and another is abandoned.
    let mut done = Partial::open(&local.path().join("done"), "peer docs:/done", false).await?;
    done.sink().0.write_all(b"done").await?;
    done.finish(false).await?;
    let abandoned = Partial::open(&local.path().join("gone"), "peer docs:/gone", false).await?;
    abandoned.discard().await?;

    // Then: the directory stays, empty, while one a download made goes when it ends.
    assert_eq!(std::fs::read_dir(&directory)?.count(), 0);
    let other = TempRoot::new("download-own-directory")?;
    let mut own = Partial::open(&other.path().join("done"), "peer docs:/done", false).await?;
    own.sink().0.write_all(b"done").await?;
    own.finish(false).await?;
    assert!(!other.path().join(PRIVATE_DIRECTORY).exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_download_whose_directory_was_swapped_publishes_nothing_and_keeps_both() -> TestResult {
    // Given: two downloads to `report`, one in `a` and one in `b`, each holding a prefix.
    let local = TempRoot::new("download-rotation")?;
    let (a, b) = (local.path().join("a"), local.path().join("b"));
    std::fs::create_dir(&a)?;
    std::fs::create_dir(&b)?;
    let mut first = Partial::open(&a.join("report"), "peer docs:/first", false).await?;
    first.sink().0.write_all(b"first").await?;
    let mut second = Partial::open(&b.join("report"), "peer docs:/second", false).await?;
    second.begin(ContentIdentity::new(100, 1)).await?;
    second.sink().0.write_all(b"second").await?;
    second.sink().0.flush().await?;

    // When: `a` is moved away and `b` takes its place, then the first download publishes.
    let moved = local.path().join("a2");
    std::fs::rename(&a, &moved)?;
    std::fs::rename(&b, &a)?;
    let published = first.finish(false).await;

    // Then: nothing is published anywhere, the first keeps its progress where its directory
    // went, and the second's files are exactly as they were.
    assert!(published.is_err());
    assert!(!a.join("report").exists());
    assert!(!moved.join("report").exists());
    assert_eq!(
        std::fs::read(partial_path(&moved.join("report"))?)?,
        b"first"
    );
    assert_eq!(std::fs::read(partial_path(&a.join("report"))?)?, b"second");
    drop(second);
    let resumed = Partial::open(&a.join("report"), "peer docs:/second", true).await?;
    assert_eq!(resumed.offset(), 6);
    resumed.discard().await?;
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn a_download_whose_junction_was_repointed_publishes_nothing_and_keeps_both() -> TestResult {
    // Given: a download to `report` through the junction `link` to `a`, and another to
    // `report` in `b`, each holding a prefix.
    let local = TempRoot::new("download-junction")?;
    let (a, b, link) = (
        local.path().join("a"),
        local.path().join("b"),
        local.path().join("link"),
    );
    std::fs::create_dir(&a)?;
    std::fs::create_dir(&b)?;
    junction(&link, &a)?;
    let mut first = Partial::open(&link.join("report"), "peer docs:/first", false).await?;
    first.sink().0.write_all(b"first").await?;
    let mut second = Partial::open(&b.join("report"), "peer docs:/second", false).await?;
    second.begin(ContentIdentity::new(100, 1)).await?;
    second.sink().0.write_all(b"second").await?;
    second.sink().0.flush().await?;

    // When: the junction is pointed at `b`, then the first download publishes.
    std::fs::remove_dir(&link)?;
    junction(&link, &b)?;
    let published = first.finish(false).await;

    // Then: nothing is published anywhere, and each keeps its own progress.
    assert!(published.is_err());
    assert!(!a.join("report").exists());
    assert!(!b.join("report").exists());
    assert_eq!(std::fs::read(partial_path(&a.join("report"))?)?, b"first");
    drop(second);
    assert_eq!(std::fs::read(partial_path(&b.join("report"))?)?, b"second");
    let resumed = Partial::open(&b.join("report"), "peer docs:/second", true).await?;
    assert_eq!(resumed.offset(), 6);
    resumed.discard().await?;
    Ok(())
}

/// Makes `link` a junction to `target`; unlike a symbolic link, it needs no privilege.
#[cfg(windows)]
fn junction(link: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    let status = std::process::Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("mklink /J failed: {status}")))
    }
}

#[tokio::test]
async fn a_destination_with_the_longest_name_a_component_may_have_downloads() -> TestResult {
    // Given: a destination whose name has the 255 bytes most file systems allow.
    let local = TempRoot::new("download-long-name")?;
    let destination = local.path().join("n".repeat(255));

    // When: its helper files are made and it is published.
    let mut partial = Partial::open(&destination, "peer docs:/long", false).await?;
    partial.sink().0.write_all(b"long").await?;
    partial.finish(false).await?;

    // Then: helper names never grow with the destination's.
    assert_eq!(std::fs::read(&destination)?, b"long");
    assert!(!local.path().join(PRIVATE_DIRECTORY).exists());
    Ok(())
}

#[tokio::test]
async fn an_operators_files_in_its_private_directory_are_kept() -> TestResult {
    // Given: the operator's private directory holding its own `created` file, an empty
    // `locks` directory, and a note.
    let local = TempRoot::new("download-operator-files")?;
    let directory = local.path().join(PRIVATE_DIRECTORY);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&directory)?;
    #[cfg(windows)]
    ma2a_services::windows_files::create_protected_dir(&directory)?;
    std::fs::write(directory.join("created"), b"the operator's own")?;
    std::fs::create_dir(directory.join("locks"))?;
    std::fs::write(directory.join("note"), b"keep")?;

    // When: one download completes and another is abandoned.
    let mut done = Partial::open(&local.path().join("done"), "peer docs:/done", false).await?;
    done.sink().0.write_all(b"done").await?;
    done.finish(false).await?;
    let abandoned = Partial::open(&local.path().join("gone"), "peer docs:/gone", false).await?;
    abandoned.discard().await?;

    // Then: every one of them is exactly as it was.
    assert_eq!(
        std::fs::read(directory.join("created"))?,
        b"the operator's own"
    );
    assert_eq!(std::fs::read_dir(directory.join("locks"))?.count(), 0);
    assert_eq!(std::fs::read(directory.join("note"))?, b"keep");
    assert_eq!(std::fs::read_dir(&directory)?.count(), 3);
    Ok(())
}

#[tokio::test]
async fn trailing_separators_and_terminal_dots_are_refused_without_touching_existing_files()
-> TestResult {
    let append_raw = |base: &std::path::Path, suffix: &str| {
        let mut raw = base.as_os_str().to_os_string();
        raw.push(suffix);
        std::path::PathBuf::from(raw)
    };
    let local = TempRoot::new("download-dir-syntax")?;
    let existing = local.path().join("existing");
    std::fs::write(&existing, b"original")?;

    let absent_base = local.path().join("absent");
    let bad_paths = [
        append_raw(&absent_base, "/"),
        append_raw(&absent_base, "/."),
        append_raw(&absent_base, "/./"),
        append_raw(&existing, "/"),
        append_raw(&existing, "/."),
        append_raw(&existing, "/./"),
        std::path::PathBuf::from("absent/"),
        std::path::PathBuf::from("other/."),
    ];
    #[cfg(windows)]
    let extra_windows = [
        append_raw(&absent_base, "\\"),
        append_raw(&absent_base, "\\."),
        append_raw(&existing, "\\"),
        append_raw(&existing, "\\."),
    ];
    #[cfg(not(windows))]
    let extra_windows: [std::path::PathBuf; 0] = [];

    for destination in bad_paths.into_iter().chain(extra_windows) {
        assert_eq!(
            partial_path(&destination).err().map(|e| e.kind()),
            Some(ErrorKind::InvalidInput),
            "{destination:?}: partial_path must reject trailing separator or terminal dot"
        );
        for resume in [false, true] {
            let opened = Partial::open(&destination, "peer docs:/file", resume).await;
            assert_eq!(
                opened.err().map(|e| e.kind()),
                Some(ErrorKind::InvalidInput),
                "{destination:?} (resume={resume}): Partial::open must reject trailing separator or terminal dot"
            );
        }
    }

    assert_eq!(std::fs::read(&existing)?, b"original");
    assert!(!local.path().join(PRIVATE_DIRECTORY).exists());
    Ok(())
}

#[cfg(windows)]
fn windows_short_name(path: &std::path::Path) -> std::io::Result<Option<String>> {
    let display = path.display().to_string();
    let plain = display.strip_prefix(r"\\?\").unwrap_or(&display);
    let escaped = plain.replace('\'', "''");
    let script = format!(
        "$fso = New-Object -ComObject Scripting.FileSystemObject; \
         if (Test-Path -LiteralPath '{escaped}' -PathType Container) {{ \
             $fso.GetFolder('{escaped}').ShortName \
         }} else {{ \
             $fso.GetFile('{escaped}').ShortName \
         }}"
    );
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "short-name lookup failed: {}",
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
#[tokio::test]
async fn windows_long_and_short_names_share_one_download_lease() -> TestResult {
    let local = TempRoot::new("download-8dot3-lease")?;
    // Create an earlier sibling so destination and lock directories assign distinct 8.3 aliases.
    std::fs::write(local.path().join("long report alpha.txt"), b"alpha")?;
    let long_path = local.path().join("long report beta.txt");
    std::fs::write(&long_path, b"original")?;

    let short_name = windows_short_name(&long_path)?
        .ok_or("volume did not assign an 8.3 short name to long report beta.txt")?;
    let short_path = local.path().join(&short_name);
    assert_ne!(short_name.to_ascii_lowercase(), "long report beta.txt");

    let held = Partial::open(&long_path, "peer docs:/beta", false).await?;
    let second = Partial::open(&short_path, "peer docs:/other", false).await;
    assert_eq!(
        second.err().map(|error| error.kind()),
        Some(ErrorKind::WouldBlock),
        "short alias {short_name} must be refused while long name holds lease"
    );
    assert_eq!(std::fs::read(&long_path)?, b"original");

    held.discard().await?;

    // Reverse order: short alias first, long name second.
    let mut held_short = Partial::open(&short_path, "peer docs:/beta", false).await?;
    let second_long = Partial::open(&long_path, "peer docs:/other", false).await;
    assert_eq!(
        second_long.err().map(|error| error.kind()),
        Some(ErrorKind::WouldBlock),
        "long name must be refused while short alias {short_name} holds lease"
    );
    assert_eq!(std::fs::read(&long_path)?, b"original");
    held_short.sink().0.write_all(b"published-first").await?;
    held_short.finish(true).await?;
    assert_eq!(std::fs::read(&long_path)?, b"published-first");
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn windows_short_alias_of_private_directory_is_refused_without_touching_private_dir()
-> TestResult {
    let local = TempRoot::new("download-8dot3-private")?;
    let private = local.path().join(PRIVATE_DIRECTORY);
    ma2a_services::windows_files::create_protected_dir(&private)?;
    std::fs::write(private.join("retained.ma2a-part"), b"retained")?;

    let short_private = windows_short_name(&private)?
        .ok_or("volume did not assign an 8.3 short name to .ma2a-downloads")?;
    assert_ne!(short_private.to_ascii_lowercase(), PRIVATE_DIRECTORY);

    for resume in [false, true] {
        let opened = Partial::open(
            &local.path().join(&short_private),
            "peer docs:/file",
            resume,
        )
        .await;
        assert_eq!(
            opened.err().map(|error| error.kind()),
            Some(ErrorKind::InvalidInput),
            "short alias {short_private} of {PRIVATE_DIRECTORY} must be refused (resume={resume})"
        );
    }
    assert_eq!(
        std::fs::read(private.join("retained.ma2a-part"))?,
        b"retained"
    );
    assert!(
        !private.join("locks").exists(),
        "refused short alias must not leave a lock directory inside private directory"
    );

    // When `.ma2a-downloads` does not exist yet, passing the short alias it would receive on
    // creation must also be refused without leaving `.ma2a-downloads` behind.
    let fresh = TempRoot::new("download-8dot3-fresh")?;
    let fresh_private = fresh.path().join(PRIVATE_DIRECTORY);
    std::fs::create_dir(&fresh_private)?;
    let fresh_short = windows_short_name(&fresh_private)?
        .ok_or("volume did not assign an 8.3 short name to fresh .ma2a-downloads")?;
    std::fs::remove_dir(&fresh_private)?;

    let opened_fresh =
        Partial::open(&fresh.path().join(&fresh_short), "peer docs:/file", false).await;
    assert_eq!(
        opened_fresh.err().map(|error| error.kind()),
        Some(ErrorKind::InvalidInput),
        "short alias {fresh_short} must be refused even when .ma2a-downloads starts absent"
    );
    assert!(!fresh_private.exists());
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn windows_unicode_case_variant_destination_replaces_and_resumes() -> TestResult {
    let local = TempRoot::new("download-unicode-case")?;
    let lower = local.path().join("caf\u{00e9}.txt");
    let upper = local.path().join("CAF\u{00c9}.txt");

    // Absent at open, then Unicode uppercase variant appears before replace publish.
    let mut partial = Partial::open(&lower, "peer docs:/cafe", false).await?;
    partial.sink().0.write_all(b"new-cafe").await?;
    std::fs::write(&upper, b"old-cafe")?;
    partial.finish(true).await?;
    assert_eq!(std::fs::read(&lower)?, b"new-cafe");

    // Progress started while absent must resume when the Unicode case variant exists later.
    let resume_dir = TempRoot::new("download-unicode-resume")?;
    let resume_lower = resume_dir.path().join("caf\u{00e9}.txt");
    let resume_upper = resume_dir.path().join("CAF\u{00c9}.txt");

    let mut first = Partial::open(&resume_lower, "peer docs:/cafe", true).await?;
    first.begin(ContentIdentity::new(10, 1)).await?;
    first.sink().0.write_all(b"prefix").await?;
    first.sink().0.flush().await?;
    drop(first);

    std::fs::write(&resume_upper, b"existing")?;
    let mut resumed = Partial::open(&resume_lower, "peer docs:/cafe", true).await?;
    assert_eq!(
        resumed.offset(),
        6,
        "resuming caf\u{00e9}.txt must keep its partial name when CAF\u{00c9}.txt exists"
    );
    resumed.sink().0.write_all(b"tail").await?;
    resumed.finish(true).await?;
    assert_eq!(std::fs::read(&resume_lower)?, b"prefixtail");
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn windows_late_short_alias_created_before_finish_is_refused_without_overwriting()
-> TestResult {
    let local = TempRoot::new("download-late-8dot3")?;
    let long_path = local.path().join("report-long-name.txt");
    std::fs::write(&long_path, b"probe")?;
    let short_name = windows_short_name(&long_path)?
        .ok_or("volume did not assign an 8.3 short name to report-long-name.txt")?;
    std::fs::remove_file(&long_path)?;

    let short_path = local.path().join(&short_name);
    let mut partial = Partial::open(&short_path, "peer docs:/report", false).await?;
    partial.sink().0.write_all(b"download-payload").await?;

    std::fs::write(&long_path, b"unleased-keep")?;
    let published = partial.finish(true).await;
    assert_eq!(
        published.err().map(|error| error.kind()),
        Some(ErrorKind::WouldBlock),
        "late file taking short alias {short_name} must be refused on finish(true)"
    );
    assert_eq!(std::fs::read(&long_path)?, b"unleased-keep");

    // Same late alias collision with replace = false also routes through end_windows::publish.
    let local_no_replace = TempRoot::new("download-late-8dot3-noreplace")?;
    let long_no_replace = local_no_replace.path().join("report-long-name.txt");
    std::fs::write(&long_no_replace, b"probe")?;
    let short_no_replace = windows_short_name(&long_no_replace)?
        .ok_or("volume did not assign an 8.3 short name to report-long-name.txt")?;
    std::fs::remove_file(&long_no_replace)?;
    let mut partial = Partial::open(
        &local_no_replace.path().join(&short_no_replace),
        "peer docs:/report",
        false,
    )
    .await?;
    partial.sink().0.write_all(b"download-payload").await?;
    std::fs::write(&long_no_replace, b"unleased-keep")?;
    let published = partial.finish(false).await;
    assert_eq!(
        published.err().map(|error| error.kind()),
        Some(ErrorKind::WouldBlock),
        "late file taking short alias {short_no_replace} must be refused on finish(false)"
    );
    assert_eq!(std::fs::read(&long_no_replace)?, b"unleased-keep");
    Ok(())
}
