//! Native Windows token file pinning, ACL, and long-path tests.

use std::io::Write as _;

use super::{Scratch, TestResult, claim, remove_if_ours, write_private};
use crate::a2a::token_file::{locate, windows::Stage};

#[test]
fn long_staging_and_token_paths_succeed_on_windows() -> TestResult {
    use std::os::windows::ffi::OsStrExt as _;

    let scratch = Scratch::new("long-win")?;
    let root_len = scratch.path().as_os_str().encode_wide().count();
    let pad_len = 225_usize.saturating_sub(root_len).max(32);
    let parent = scratch.path().join("t".repeat(pad_len));
    std::fs::create_dir(&parent)?;
    // Parent stays under 248, while `.ma2a-a2a-stage-<32hex>` and the token/lock paths cross 260.
    assert!(parent.as_os_str().encode_wide().count() < 248);
    let path = parent.join("a2a-token-0123456789abcdef0123456789abcdef");
    assert!(path.as_os_str().encode_wide().count() > 260);

    let held = claim(&path).map_err(|error| error.to_string())?;
    write_private(held.path(), "secret").map_err(|error| error.to_string())?;
    assert_eq!(std::fs::read_to_string(held.path())?, "secret");
    remove_if_ours(held.path(), "secret");
    assert!(!held.path().exists());
    drop(held);
    Ok(())
}

#[test]
fn non_private_staging_directory_is_refused_and_kept_on_windows() -> TestResult {
    let scratch = Scratch::new("non-private-stage")?;
    let stage = scratch.path().join(".ma2a-a2a-stage-nonprivate");
    std::fs::create_dir(&stage)?;
    let status = std::process::Command::new("icacls")
        .arg(&stage)
        .args(["/grant", "*S-1-1-0:(OI)(CI)(R)"])
        .stdout(std::process::Stdio::null())
        .status()?;
    assert!(status.success());
    let marker = stage.join("marker");
    std::fs::write(&marker, "keep")?;
    let dest = scratch.path().join("a2a-token");

    let (parent_pin, parent, name) = locate(&dest).map_err(|error| error.to_string())?;
    let pinned = Stage::pin_existing((parent_pin, &parent), stage, name);

    assert!(
        pinned.is_err(),
        "opening a non-private staging directory must be refused"
    );
    assert!(!dest.exists());
    assert_eq!(std::fs::read_to_string(&marker)?, "keep");
    Ok(())
}

#[test]
fn staging_and_lock_directories_stay_pinned_through_publication_on_windows() -> TestResult {
    let scratch = Scratch::new("pinned-win")?;
    let path = scratch.path().join("a2a-token");
    let held = claim(&path).map_err(|error| error.to_string())?;
    let locks = scratch.path().join(".ma2a-a2a-locks");
    assert!(
        std::fs::rename(&locks, scratch.path().join("moved-locks")).is_err(),
        "lock directory must stay pinned while the claim is held"
    );

    let (parent_pin, parent, name) = locate(&path).map_err(|error| error.to_string())?;
    let stage = Stage::create(
        (parent_pin, &parent),
        name,
        [".ma2a-a2a-stage-pinned".to_owned()],
    )
    .map_err(|error| error.to_string())?;
    let mut staged_file = ma2a_services::windows_files::create_protected_file(&stage.staged())?;
    staged_file.write_all(b"marker-secret")?;
    staged_file.sync_all()?;
    drop(staged_file);

    assert!(
        std::fs::rename(stage.path(), scratch.path().join("moved-stage")).is_err(),
        "verified staging directory must stay pinned after file close through publication"
    );
    drop(stage);

    write_private(held.path(), "marker-secret").map_err(|error| error.to_string())?;
    assert_eq!(std::fs::read_to_string(held.path())?, "marker-secret");
    drop(held);
    Ok(())
}

#[test]
fn reserved_and_trailing_dot_space_token_paths_are_refused_on_windows() -> TestResult {
    let scratch = Scratch::new("win-bad-names")?;
    let existing = scratch.path().join("token");
    std::fs::write(&existing, "keep")?;

    for bad in [
        "token.",
        "token ",
        "token..",
        "CON",
        "NUL.txt",
        "token:stream",
        "token\\",
        "token\\.",
    ] {
        let path = scratch.path().join(bad);
        assert!(claim(&path).is_err(), "{bad}: claim must reject");
        assert!(
            write_private(&path, "new").is_err(),
            "{bad}: write_private must reject"
        );
    }
    let nested = scratch.path().join("sub.").join("token");
    assert!(claim(&nested).is_err(), "nested trailing-dot dir must fail");
    assert_eq!(std::fs::read_to_string(&existing)?, "keep");
    assert!(!scratch.path().join(".ma2a-a2a-locks").exists());
    Ok(())
}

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

#[test]
fn windows_long_and_short_names_share_one_token_claim() -> TestResult {
    let scratch = Scratch::new("win-8dot3-claim")?;
    std::fs::write(scratch.path().join("long token alpha.txt"), "alpha")?;
    let long_path = scratch.path().join("long token beta.txt");
    std::fs::write(&long_path, "original-token")?;

    let short_name = windows_short_name(&long_path)?
        .ok_or("volume did not assign an 8.3 short name to long token beta.txt")?;
    let short_path = scratch.path().join(&short_name);

    let first = claim(&long_path).map_err(|error| error.to_string())?;
    assert!(
        claim(&short_path).is_err(),
        "short alias {short_name} must be refused while long name holds token claim"
    );
    assert_eq!(std::fs::read_to_string(&long_path)?, "original-token");
    drop(first);

    let second = claim(&short_path).map_err(|error| error.to_string())?;
    assert!(
        claim(&long_path).is_err(),
        "long name must be refused while short alias {short_name} holds token claim"
    );
    assert_eq!(std::fs::read_to_string(&long_path)?, "original-token");
    drop(second);
    Ok(())
}

#[test]
fn missing_token_initial_claim_and_publication_is_serialized_on_windows() -> TestResult {
    use std::sync::mpsc;

    let scratch = Scratch::new("win-missing-serialize")?;
    let long_path = scratch.path().join("long token missing.txt");
    let short_path = scratch.path().join("LONGTO~1.TXT");

    let (ready_tx, ready_rx) = mpsc::channel();
    let long_for_thread = long_path.clone();
    let first_thread = std::thread::spawn(move || {
        crate::a2a::token_file::claim_published_with_hook(&long_for_thread, "token-first", || {
            let _sent = ready_tx.send(());
            std::thread::sleep(std::time::Duration::from_millis(80));
        })
        .map_err(|error| error.to_string())
    });

    ready_rx.recv()?;
    let second = crate::a2a::token_file::claim_published(&short_path, "token-second");
    let first = first_thread
        .join()
        .map_err(|_| std::io::Error::other("first thread panicked"))?
        .map_err(std::io::Error::other)?;

    assert!(
        second.is_err(),
        "short alias claim for previously missing token must wait for initial publish and be refused"
    );
    assert_eq!(
        windows_short_name(&long_path)?,
        Some("LONGTO~1.TXT".to_owned())
    );
    assert_eq!(std::fs::read_to_string(&long_path)?, "token-first");
    drop(first);
    Ok(())
}

#[test]
fn windows_wildcard_and_control_char_token_paths_are_refused() -> TestResult {
    let scratch = Scratch::new("win-wildcards")?;
    let existing = scratch.path().join("important.txt");
    std::fs::write(&existing, "original-token")?;

    for bad in [
        "<",
        ">",
        "important\"",
        "important<",
        "important>",
        "bad|name",
        "bad?name",
        "bad*name",
        "bad\x01name",
    ] {
        let path = scratch.path().join(bad);
        assert!(claim(&path).is_err(), "{bad:?}: claim must reject");
        assert!(
            crate::a2a::token_file::claim_published(&path, "new").is_err(),
            "{bad:?}: claim_published must reject"
        );
        assert!(
            write_private(&path, "new").is_err(),
            "{bad:?}: write_private must reject"
        );
    }

    assert_eq!(std::fs::read_to_string(&existing)?, "original-token");
    assert!(!scratch.path().join(".ma2a-a2a-locks").exists());
    Ok(())
}

#[test]
fn windows_short_alias_of_reserved_token_name_is_refused() -> TestResult {
    let scratch = Scratch::new("win-8dot3-reserved")?;
    let custom = scratch.path().join(".ma2a-a2a-custom");
    std::fs::write(&custom, "reserved-content")?;
    let ordinary = scratch.path().join("ordinary long token.txt");
    std::fs::write(&ordinary, "ordinary-content")?;

    // Initialize `.ma2a-a2a-locks` legitimately, then release the ordinary claim.
    let init = claim(&ordinary).map_err(|error| error.to_string())?;
    drop(init);
    let locks = scratch.path().join(".ma2a-a2a-locks");

    let short_locks = windows_short_name(&locks)?
        .ok_or("volume did not assign an 8.3 short name to .ma2a-a2a-locks")?;
    let short_custom = windows_short_name(&custom)?
        .ok_or("volume did not assign an 8.3 short name to .ma2a-a2a-custom")?;
    let short_ordinary = windows_short_name(&ordinary)?
        .ok_or("volume did not assign an 8.3 short name to ordinary long token.txt")?;

    for reserved_alias in [&short_locks, &short_custom] {
        let path = scratch.path().join(reserved_alias);
        assert!(
            claim(&path).is_err(),
            "short alias {reserved_alias} of reserved token path must be refused"
        );
        assert!(
            crate::a2a::token_file::claim_published(&path, "overwrite").is_err(),
            "claim_published on short alias {reserved_alias} must be refused"
        );
    }
    assert_eq!(std::fs::read_to_string(&custom)?, "reserved-content");

    let held_ordinary =
        claim(&scratch.path().join(&short_ordinary)).map_err(|error| error.to_string())?;
    drop(held_ordinary);
    Ok(())
}

#[path = "token_file_windows_alias_tests.rs"]
mod alias_tests;
