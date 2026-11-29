//! Native Windows tests verifying bound replacement across post-validation intervals.

use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use ma2a_core::service::{ServiceError, WriteMode};

use super::{
    super::{TempFile, test_hooks},
    rp, short_name, temp_root,
};
use crate::files::resolve;

#[test]
fn replace_keeps_verified_target_pinned_during_validation() -> Result<(), Box<dyn std::error::Error>>
{
    let root = temp_root("c06-pinned-target")?;
    let staging = root
        .0
        .join(".ma2a-upload-00112233445566778899aabbccddeeff.part");
    fs::write(&staging, b"probe")?;
    let alias = short_name(&staging)?;
    assert_ne!(alias, ".ma2a-upload-00112233445566778899aabbccddeeff.part");
    fs::remove_file(&staging)?;

    // While the verified entry is held without delete sharing, an attempt to unlink it and swap
    // in a reserved staging file cannot remove it; only the verified entry is replaced.
    let ordinary = root.0.join(&alias);
    fs::write(&ordinary, b"ordinary-victim")?;
    let remote = rp(&alias)?;
    let (parent, name, existing) = resolve::destination(&root.0, &remote)?;
    assert!(existing.is_some());
    let dir_path = parent.path().to_path_buf();
    let mut temp = TempFile::create(parent, ".ma2a-write-c06-pin.tmp")?;
    temp.write(b"new-ordinary-payload")?;

    let unlink_blocked = Arc::new(AtomicBool::new(false));
    let unlink_blocked_hook = Arc::clone(&unlink_blocked);
    let swap_ordinary = ordinary.clone();
    let swap_staging = staging.clone();
    let _hook = test_hooks::on_after_validation(&dir_path, move || {
        if fs::remove_file(&swap_ordinary).is_err() {
            unlink_blocked_hook.store(true, Ordering::Release);
        }
        let _written = fs::write(&swap_staging, b"protected-staging");
    });

    temp.finalize(name, WriteMode::Replace)?;
    assert!(
        unlink_blocked.load(Ordering::Acquire),
        "verified destination handle must prevent concurrent unlink"
    );
    assert_eq!(fs::read(&ordinary)?, b"new-ordinary-payload");
    assert_eq!(fs::read(&staging)?, b"protected-staging");
    Ok(())
}

#[test]
fn replace_retries_and_refuses_reserved_alias_taking_freed_name()
-> Result<(), Box<dyn std::error::Error>> {
    let root = temp_root("c06-after-moved")?;
    let probe = root
        .0
        .join(".ma2a-upload-00112233445566778899aabbccddeeff.part");
    fs::write(&probe, b"probe")?;
    let alias = short_name(&probe)?;
    assert_ne!(alias, ".ma2a-upload-00112233445566778899aabbccddeeff.part");
    fs::remove_file(&probe)?;

    // Even if a late reserved staging file claims the freed short name right after the old entry
    // is moved aside and before no-clobber publication, publication retries, refuses with
    // InvalidPath, and leaves the staging file intact.
    let ordinary = root.0.join(&alias);
    fs::write(&ordinary, b"ordinary-victim")?;
    let staging = root
        .0
        .join(".ma2a-upload-ffeeddccbbaa99887766554433221100.part");
    let remote = rp(&alias)?;
    let (parent, name, existing) = resolve::destination(&root.0, &remote)?;
    assert!(existing.is_some());
    let dir_path = parent.path().to_path_buf();
    let mut temp = TempFile::create(parent, ".ma2a-write-c06-moved.tmp")?;
    temp.write(b"attacker-payload")?;

    let swap_staging = staging.clone();
    let _hook = test_hooks::on_after_target_moved(&dir_path, move || {
        let _written = fs::write(&swap_staging, b"protected-staging-2");
    });

    let result = temp.finalize(name, WriteMode::Replace);
    assert_eq!(result, Err(ServiceError::InvalidPath));
    assert_eq!(fs::read(&staging)?, b"protected-staging-2");
    assert_eq!(short_name(&staging)?, alias);
    Ok(())
}
