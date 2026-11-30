//! Native Windows token file ACL, locking, and path validation tests.

use std::os::windows::fs::OpenOptionsExt as _;

use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, READ_CONTROL};

use super::{Scratch, TestResult, claim, claim_published, remove_if_ours, write_private};

fn assert_protected_acl(path: &std::path::Path) -> TestResult {
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL)
        .open(path)?;
    let sddl = ma2a_services::windows_acl::owner_and_dacl(&file)?;
    let is_user = ma2a_services::windows_acl::current_user_matcher()?;
    let dacl = sddl
        .split_once("D:")
        .map(|(_, rest)| rest)
        .ok_or_else(|| format!("missing DACL in SDDL: {sddl}"))?;
    assert!(
        dacl.starts_with("P(") || dacl.starts_with("PAI("),
        "expected protected DACL on {}: {sddl}",
        path.display()
    );
    let mut aces = dacl
        .split('(')
        .skip(1)
        .map(|part| part.trim_end_matches(')'));
    let mut saw_ace = false;
    for ace in &mut aces {
        saw_ace = true;
        let trustee = ace.rsplit(';').next().unwrap_or_default();
        assert!(
            is_user(trustee) || trustee == "SY",
            "unexpected trustee {trustee:?} in SDDL {sddl} on {}",
            path.display()
        );
    }
    assert!(saw_ace, "empty DACL in SDDL: {sddl}");
    Ok(())
}

#[test]
fn published_token_and_lock_have_protected_acls_on_windows() -> TestResult {
    let scratch = Scratch::new("acl-win")?;
    let path = scratch.path().join("a2a-token");

    let held = claim_published(&path, "first-secret").map_err(|error| error.to_string())?;
    assert_eq!(std::fs::read_to_string(held.path())?, "first-secret");
    assert_protected_acl(held.path())?;
    assert_protected_acl(&scratch.path().join("a2a-token.lock"))?;

    assert!(claim_published(&path, "second-secret").is_err());
    assert_eq!(std::fs::read_to_string(held.path())?, "first-secret");
    drop(held);

    let replaced = claim_published(&path, "second-secret").map_err(|error| error.to_string())?;
    assert_eq!(std::fs::read_to_string(replaced.path())?, "second-secret");
    assert_protected_acl(replaced.path())?;
    remove_if_ours(replaced.path(), "second-secret");
    assert!(!replaced.path().exists());
    drop(replaced);
    Ok(())
}

#[test]
fn long_token_paths_succeed_on_windows() -> TestResult {
    use std::os::windows::ffi::OsStrExt as _;

    let scratch = Scratch::new("long-win")?;
    let root_len = scratch.path().as_os_str().encode_wide().count();
    let pad_len = 225_usize.saturating_sub(root_len).max(32);
    let parent = scratch.path().join("t".repeat(pad_len));
    std::fs::create_dir(&parent)?;
    assert!(parent.as_os_str().encode_wide().count() < 248);
    let path = parent.join("a2a-token-0123456789abcdef0123456789abcdef");
    assert!(path.as_os_str().encode_wide().count() > 260);

    let held = claim_published(&path, "secret").map_err(|error| error.to_string())?;
    assert_eq!(std::fs::read_to_string(held.path())?, "secret");
    remove_if_ours(held.path(), "secret");
    assert!(!held.path().exists());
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
    assert!(!scratch.path().join("token.lock").exists());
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
            claim_published(&path, "new").is_err(),
            "{bad:?}: claim_published must reject"
        );
        assert!(
            write_private(&path, "new").is_err(),
            "{bad:?}: write_private must reject"
        );
    }

    assert_eq!(std::fs::read_to_string(&existing)?, "original-token");
    assert!(!scratch.path().join("important.txt.lock").exists());
    Ok(())
}
