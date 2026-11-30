//! Claiming and writing the adapter's token file.

use std::path::{Path, PathBuf};

use super::{Published, claim, claim_published, remove_if_ours, write_private};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A fresh directory for one test, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("ma2a-a2a-{name}-{}", std::process::id()));
        let _stale = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Ok(canon) = std::fs::canonicalize(&self.0) {
            let _removed = std::fs::remove_dir_all(&canon);
        }
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn names(directory: &Path) -> Result<Vec<String>, std::io::Error> {
    let mut names = std::fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort();
    Ok(names)
}

#[test]
fn a_second_adapter_on_a_claimed_token_file_is_refused_until_the_first_stops() -> TestResult {
    let scratch = Scratch::new("claim")?;
    let path = scratch.path().join("a2a-token");

    let first = claim_published(&path, "first-token").map_err(|error| error.to_string())?;
    let refused = claim_published(&path, "second-token")
        .err()
        .map(|error| error.to_string());
    assert!(refused.is_some_and(|message| message.contains("--token-file")));
    assert_eq!(std::fs::read_to_string(&path)?, "first-token");
    assert!(claim(&scratch.path().join("other-token")).is_ok());
    // Another spelling of the same path is the same claim.
    assert!(claim(&scratch.path().join(".").join("a2a-token")).is_err());
    drop(first);
    let second = claim_published(&path, "second-token").map_err(|error| error.to_string())?;
    assert_eq!(std::fs::read_to_string(&path)?, "second-token");
    drop(second);
    Ok(())
}

#[cfg(unix)]
#[test]
fn every_runtime_of_this_account_contends_for_one_token_file() -> TestResult {
    // Given: one adapter holding a token file, reached through two directory spellings, as two
    // Runtimes with different state directories would name it.
    let scratch = Scratch::new("shared")?;
    std::fs::create_dir(scratch.path().join("real"))?;
    std::os::unix::fs::symlink(scratch.path().join("real"), scratch.path().join("link"))?;
    let first = claim(&scratch.path().join("real").join("token")).map_err(|e| e.to_string())?;

    // Then: the second claim fails before anything is written.
    assert!(claim(&scratch.path().join("link").join("token")).is_err());
    drop(first);
    Ok(())
}

#[cfg(unix)]
#[test]
fn the_published_token_is_owner_only() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let scratch = Scratch::new("mode")?;
    let path = scratch.path().join("a2a-token");
    let held = claim_published(&path, "secret").map_err(|error| error.to_string())?;
    assert_eq!(
        std::fs::metadata(&path)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(scratch.path().join("a2a-token.lock"))?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    drop(held);
    Ok(())
}

#[test]
fn a_stopping_adapter_leaves_a_token_another_adapter_wrote_since() -> TestResult {
    let scratch = Scratch::new("token")?;
    let path = scratch.path().join("a2a-token");
    write_private(&path, "first").map_err(|error| error.to_string())?;
    write_private(&path, "second").map_err(|error| error.to_string())?;

    remove_if_ours(&path, "first");
    assert_eq!(std::fs::read_to_string(&path)?, "second");
    remove_if_ours(&path, "second");
    assert!(!path.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_stopping_adapter_reads_no_link_or_fifo_in_place_of_its_token() -> TestResult {
    let scratch = Scratch::new("token-swapped")?;
    let path = scratch.path().join("a2a-token");
    let elsewhere = scratch.path().join("elsewhere");
    std::fs::write(&elsewhere, "ours")?;
    std::os::unix::fs::symlink(&elsewhere, &path)?;

    // A link to a file holding the token is not the token file.
    remove_if_ours(&path, "ours");
    assert!(std::fs::symlink_metadata(&path).is_ok());

    // Nor is a FIFO, and reading it would block the stop.
    std::fs::remove_file(&path)?;
    let made = std::process::Command::new("mkfifo").arg(&path).status()?;
    assert!(made.success());
    remove_if_ours(&path, "ours");
    assert!(std::fs::symlink_metadata(&path).is_ok());
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_claim_keeps_the_directory_its_path_resolved_to() -> TestResult {
    // Given: a token file claimed through a link to `a`.
    let scratch = Scratch::new("repointed")?;
    let (a, b, link) = (
        scratch.path().join("a"),
        scratch.path().join("b"),
        scratch.path().join("link"),
    );
    std::fs::create_dir(&a)?;
    std::fs::create_dir(&b)?;
    std::os::unix::fs::symlink(&a, &link)?;
    let held = claim(&link.join("token")).map_err(|error| error.to_string())?;

    // When: the link is pointed at `b`, then the token is written and the adapter stops.
    std::fs::remove_file(&link)?;
    std::os::unix::fs::symlink(&b, &link)?;
    write_private(held.path(), "secret").map_err(|error| error.to_string())?;

    // Then: the token is beside the lock it was claimed with, and `b` holds nothing.
    assert_eq!(std::fs::read(a.join("token"))?, b"secret");
    assert!(names(&b)?.is_empty());
    // A second adapter through the repointed link names another file and may claim it.
    assert!(claim(&link.join("token")).is_ok());
    drop(held);
    Ok(())
}

#[test]
fn a_published_token_is_removed_however_the_adapter_ends() -> TestResult {
    // Given: a published token file.
    let scratch = Scratch::new("published")?;
    let path = scratch.path().join("token");
    write_private(&path, "first").map_err(|error| error.to_string())?;

    // When / Then: dropping a guard for another token keeps it; its own guard removes it.
    drop(Published {
        path: &path,
        token: "other",
    });
    assert!(path.exists());
    drop(Published {
        path: &path,
        token: "first",
    });
    assert!(!path.exists());
    Ok(())
}

#[test]
fn directory_syntax_token_paths_are_refused() -> TestResult {
    let scratch = Scratch::new("dir-syntax")?;
    let existing = scratch.path().join("existing");
    std::fs::write(&existing, "keep")?;

    for bad in [
        scratch.path().join("absent/"),
        scratch.path().join("absent/."),
        scratch.path().join("existing/"),
        scratch.path().join("existing/."),
    ] {
        assert!(claim(&bad).is_err(), "claim({bad:?}) must fail");
        assert!(
            write_private(&bad, "x").is_err(),
            "write_private({bad:?}) must fail"
        );
    }
    assert_eq!(std::fs::read_to_string(&existing)?, "keep");
    assert!(!scratch.path().join("existing.lock").exists());
    Ok(())
}

#[cfg(windows)]
#[path = "token_file_windows_tests.rs"]
mod windows_tests;
