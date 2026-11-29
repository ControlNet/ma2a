//! Tests for a download's pinned directories on Windows.

use std::ffi::OsStr;

use super::{Anchor, Open};

#[test]
fn an_anchored_directory_and_its_parent_cannot_be_renamed() -> Result<(), Box<dyn std::error::Error>>
{
    let base = std::env::temp_dir().join(format!("ma2a-anchor-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    let (parent, child) = (base.join("parent"), base.join("parent").join("child"));
    std::fs::create_dir_all(&child)?;

    let anchor = Anchor::open(&parent)?;
    let moved = std::fs::rename(&parent, base.join("moved"));
    let pinned_child = anchor.child(OsStr::new("child"));
    let child_moved = std::fs::rename(&child, parent.join("moved"));

    let was_pinned = pinned_child.map(drop);
    drop(anchor);
    std::fs::remove_dir_all(&base)?;
    assert!(moved.is_err(), "{moved:?}");
    assert!(was_pinned.is_ok(), "{was_pinned:?}");
    assert!(child_moved.is_err(), "{child_moved:?}");
    Ok(())
}

#[test]
fn open_file_refuses_to_truncate_or_write_through_a_hard_linked_helper()
-> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-anchor-link-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base)?;

    let original = b"ma2a-download v1\nstaged-backup";
    let staged = base.join("staged");
    let backup = base.join("backup");
    let solo = base.join("solo");
    std::fs::write(&staged, original)?;
    std::fs::hard_link(&staged, &backup)?;
    std::fs::write(&solo, b"solo-bytes")?;

    let anchor = Anchor::open(&base)?;
    let linked = anchor.is_linked(OsStr::new("staged"), (&anchor, OsStr::new("absent")))?;
    let truncated = anchor
        .open_file(OsStr::new("staged"), Open::Truncate)
        .map(drop);
    let existing = anchor
        .open_file(OsStr::new("staged"), Open::Existing)
        .map(drop);
    let backup_after = std::fs::read(&backup)?;

    let solo_linked = anchor.is_linked(OsStr::new("solo"), (&anchor, OsStr::new("absent")))?;
    let solo_existing = anchor
        .open_file(OsStr::new("solo"), Open::Existing)
        .map(drop);
    let solo_truncated = anchor
        .open_file(OsStr::new("solo"), Open::Truncate)
        .map(drop);
    let solo_after = std::fs::read(&solo)?;

    drop(anchor);
    std::fs::remove_dir_all(&base)?;
    assert!(linked, "multiply-linked helper must be reported as linked");
    assert!(
        truncated.is_err(),
        "Open::Truncate must refuse linked helper"
    );
    assert!(
        existing.is_err(),
        "Open::Existing must refuse linked helper"
    );
    assert_eq!(backup_after, original);
    assert!(!solo_linked);
    assert!(solo_existing.is_ok(), "{solo_existing:?}");
    assert!(solo_truncated.is_ok(), "{solo_truncated:?}");
    assert!(solo_after.is_empty());
    Ok(())
}

#[test]
fn remove_verified_dir_only_removes_the_verified_directory()
-> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-anchor-rmdir-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    let child = base.join("child");
    std::fs::create_dir_all(&child)?;

    let parent = Anchor::open(&base)?;
    let original_id = parent.child(OsStr::new("child"))?.id()?;

    // Replace `child` with a brand-new empty directory: removing by the old identity must
    // leave the replacement untouched.
    std::fs::remove_dir(&child)?;
    std::fs::create_dir(&child)?;
    let removed_old = parent.remove_verified_dir(OsStr::new("child"), original_id)?;
    let replacement_kept = child.exists();

    // A non-empty verified directory returns an error and stays in place.
    let actual_id = parent.child(OsStr::new("child"))?.id()?;
    let sentinel = child.join("keep");
    std::fs::write(&sentinel, b"keep")?;
    let non_empty = parent.remove_verified_dir(OsStr::new("child"), actual_id);
    let non_empty_kept = child.exists();

    // Once empty, removing by the verified identity deletes that exact directory handle.
    std::fs::remove_file(&sentinel)?;
    let removed_verified = parent.remove_verified_dir(OsStr::new("child"), actual_id)?;
    let gone_after = !child.exists();
    let absent_again = parent.remove_verified_dir(OsStr::new("child"), actual_id)?;

    drop(parent);
    std::fs::remove_dir_all(&base)?;
    assert!(!removed_old);
    assert!(replacement_kept);
    assert!(non_empty.is_err());
    assert!(non_empty_kept);
    assert!(removed_verified);
    assert!(gone_after);
    assert!(!absent_again);
    Ok(())
}
