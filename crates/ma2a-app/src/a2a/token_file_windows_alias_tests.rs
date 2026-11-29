//! Native Windows regression tests for nested reserved ancestors, clean refusal of reserved
//! 8.3 aliases, and late alias collisions during publication.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use super::{Scratch, TestResult, claim, windows_short_name};
use crate::{
    AppError,
    a2a::token_file::{
        claim_published, claim_published_with_hook,
        windows::test_hooks::{self, HookPoint},
    },
};

#[test]
fn nested_token_under_short_alias_of_reserved_dir_is_refused() -> TestResult {
    let scratch = Scratch::new("win-reserved-nested")?;
    let reserved = scratch.path().join(".ma2a-a2a-locks");
    let nested_parent = reserved.join("sub");
    std::fs::create_dir_all(&nested_parent)?;
    let short_reserved = windows_short_name(&reserved)?
        .ok_or("volume did not assign an 8.3 short name to .ma2a-a2a-locks")?;
    let token = scratch
        .path()
        .join(&short_reserved)
        .join("sub")
        .join("token");

    assert!(
        matches!(claim(&token), Err(AppError::Usage(_))),
        "claim through short alias of reserved ancestor must return Usage"
    );
    assert!(
        matches!(claim_published(&token, "secret"), Err(AppError::Usage(_))),
        "claim_published through short alias of reserved ancestor must return Usage"
    );
    assert!(!nested_parent.join(".ma2a-a2a-locks").exists());
    assert!(!token.exists());
    Ok(())
}

#[test]
fn refusing_existing_reserved_short_alias_leaves_no_lock_directory() -> TestResult {
    let scratch = Scratch::new("win-refuse-clean-existing")?;
    let custom = scratch.path().join(".ma2a-a2a-custom");
    std::fs::write(&custom, "reserved-content")?;
    let short_custom = windows_short_name(&custom)?
        .ok_or("volume did not assign an 8.3 short name to .ma2a-a2a-custom")?;

    let refused = claim_published(&scratch.path().join(&short_custom), "overwrite");
    assert!(
        matches!(refused, Err(AppError::Usage(_))),
        "short alias {short_custom} of .ma2a-a2a-custom must be refused as Usage"
    );
    assert!(
        !scratch.path().join(".ma2a-a2a-locks").exists(),
        "refusing an existing reserved alias must not leave .ma2a-a2a-locks behind"
    );
    assert_eq!(std::fs::read_to_string(&custom)?, "reserved-content");
    Ok(())
}

#[test]
fn refusing_new_lock_dir_short_alias_leaves_no_lock_directory() -> TestResult {
    let scratch = Scratch::new("win-refuse-clean-locks")?;
    let locks = scratch.path().join(".ma2a-a2a-locks");
    std::fs::create_dir(&locks)?;
    let short_locks = windows_short_name(&locks)?
        .ok_or("volume did not assign an 8.3 short name to .ma2a-a2a-locks")?;
    std::fs::remove_dir(&locks)?;
    assert!(!locks.exists());

    let refused = claim_published(&scratch.path().join(&short_locks), "overwrite");
    assert!(
        matches!(refused, Err(AppError::Usage(_))),
        "short alias {short_locks} of .ma2a-a2a-locks must be refused as Usage"
    );
    assert!(
        !locks.exists(),
        "refusing the alias of newly created .ma2a-a2a-locks must remove it"
    );
    Ok(())
}

#[test]
fn publish_refuses_late_reserved_alias_without_overwriting() -> TestResult {
    let scratch = Scratch::new("win-late-reserved")?;
    let init = claim(&scratch.path().join("init-token")).map_err(|error| error.to_string())?;
    drop(init);

    let custom = scratch.path().join(".ma2a-a2a-custom");
    std::fs::write(&custom, "probe")?;
    let short_custom = windows_short_name(&custom)?
        .ok_or("volume did not assign an 8.3 short name to .ma2a-a2a-custom")?;
    std::fs::remove_file(&custom)?;

    let mut hook_short = Ok(None);
    let published = claim_published_with_hook(
        &scratch.path().join(&short_custom),
        "attacker-token",
        || {
            hook_short = std::fs::write(&custom, "protected-reserved")
                .and_then(|()| windows_short_name(&custom));
        },
    );
    assert_eq!(hook_short?, Some(short_custom));
    assert!(
        matches!(published, Err(AppError::Usage(_))),
        "late reserved alias collision must fail with Usage, got {published:?}"
    );
    assert_eq!(std::fs::read_to_string(&custom)?, "protected-reserved");
    Ok(())
}

#[test]
fn publish_refuses_late_differently_named_entry_taking_short_alias() -> TestResult {
    let scratch = Scratch::new("win-late-long")?;
    let long = scratch.path().join("long token target.txt");
    std::fs::write(&long, "probe")?;
    let short_long = windows_short_name(&long)?
        .ok_or("volume did not assign an 8.3 short name to long token target.txt")?;
    std::fs::remove_file(&long)?;

    let mut hook_short = Ok(None);
    let published =
        claim_published_with_hook(&scratch.path().join(&short_long), "attacker-token", || {
            hook_short =
                std::fs::write(&long, "other-owner-token").and_then(|()| windows_short_name(&long));
        });
    assert_eq!(hook_short?, Some(short_long));
    assert!(
        matches!(published, Err(AppError::Usage(_))),
        "late differently named file taking the short alias must fail with Usage, got {published:?}"
    );
    assert_eq!(std::fs::read_to_string(&long)?, "other-owner-token");
    Ok(())
}

#[test]
fn publish_refuses_alias_matching_own_staging_directory() -> TestResult {
    let scratch = Scratch::new("win-own-stage-alias")?;
    let init = claim(&scratch.path().join("init-token")).map_err(|error| error.to_string())?;
    drop(init);

    let probe = scratch
        .path()
        .join(".ma2a-a2a-stage-00112233445566778899aabbccddeeff");
    std::fs::create_dir(&probe)?;
    let short_stage = windows_short_name(&probe)?
        .ok_or("volume did not assign an 8.3 short name to staging directory")?;
    std::fs::remove_dir(&probe)?;

    let published = claim_published(&scratch.path().join(&short_stage), "attacker-token");
    assert!(
        matches!(published, Err(AppError::Usage(_))),
        "alias {short_stage} colliding with own staging directory must fail with Usage, got {published:?}"
    );
    Ok(())
}

#[test]
fn publish_replaces_existing_entry_matching_unicode_case_variant() -> TestResult {
    let scratch = Scratch::new("win-unicode-case")?;
    let upper = scratch.path().join("CAFÉ.txt");
    let lower = scratch.path().join("café.txt");

    let mut hook_result = Ok(());
    let held = claim_published_with_hook(&lower, "new-token", || {
        hook_result = std::fs::write(&upper, "old-token");
    })
    .map_err(|error| error.to_string())?;
    hook_result?;
    assert_eq!(std::fs::read_to_string(&upper)?, "new-token");
    drop(held);
    Ok(())
}

#[test]
fn publish_keeps_verified_destination_pinned_after_validation() -> TestResult {
    let scratch = Scratch::new("win-publish-pinned")?;
    let parent = std::fs::canonicalize(scratch.path())?;
    let init = claim(&parent.join("init-token")).map_err(|error| error.to_string())?;
    drop(init);
    let custom = parent.join(".ma2a-a2a-custom");
    std::fs::write(&custom, "probe")?;
    let short_custom = windows_short_name(&custom)?
        .ok_or("volume did not assign an 8.3 short name to .ma2a-a2a-custom")?;
    std::fs::remove_file(&custom)?;

    let ordinary = parent.join(&short_custom);
    std::fs::write(&ordinary, "ordinary-token")?;

    let unlink_blocked = Arc::new(AtomicBool::new(false));
    let unlink_blocked_hook = Arc::clone(&unlink_blocked);
    let swap_ordinary = ordinary.clone();
    let swap_custom = custom.clone();
    let _hook = test_hooks::install(HookPoint::PublishValidated, &parent, move || {
        if std::fs::remove_file(&swap_ordinary).is_err() {
            unlink_blocked_hook.store(true, Ordering::Release);
        }
        let _written = std::fs::write(&swap_custom, "protected-reserved");
    });

    let held = claim_published(&ordinary, "new-ordinary-token").map_err(|e| e.to_string())?;
    assert!(
        unlink_blocked.load(Ordering::Acquire),
        "verified destination handle must prevent concurrent unlink after validation"
    );
    assert_eq!(std::fs::read_to_string(&ordinary)?, "new-ordinary-token");
    assert_eq!(std::fs::read_to_string(&custom)?, "protected-reserved");
    drop(held);
    Ok(())
}

#[test]
fn publish_retries_and_refuses_reserved_alias_taking_freed_name() -> TestResult {
    let scratch = Scratch::new("win-publish-after-moved")?;
    let parent = std::fs::canonicalize(scratch.path())?;
    let init = claim(&parent.join("init-token")).map_err(|error| error.to_string())?;
    drop(init);
    let custom = parent.join(".ma2a-a2a-custom");
    std::fs::write(&custom, "probe")?;
    let short_custom = windows_short_name(&custom)?
        .ok_or("volume did not assign an 8.3 short name to .ma2a-a2a-custom")?;
    std::fs::remove_file(&custom)?;

    let ordinary = parent.join(&short_custom);
    std::fs::write(&ordinary, "ordinary-token")?;

    let swap_custom = custom.clone();
    let _hook = test_hooks::install(HookPoint::TargetMoved, &parent, move || {
        let _written = std::fs::write(&swap_custom, "protected-reserved-2");
    });

    let result = claim_published(&ordinary, "attacker-token");
    assert!(
        matches!(result, Err(AppError::Usage(_))),
        "late reserved alias taking the freed short name must fail with Usage, got {result:?}"
    );
    assert_eq!(std::fs::read_to_string(&custom)?, "protected-reserved-2");
    assert_eq!(windows_short_name(&custom)?, Some(short_custom));
    Ok(())
}

#[path = "token_file_windows_locks_tests.rs"]
mod locks_tests;
