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
