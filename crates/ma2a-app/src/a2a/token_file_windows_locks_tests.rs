//! Native Windows regression tests for concurrent `.ma2a-a2a-locks` and `.ma2a-a2a-init`
//! setup and cleanup races.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use ma2a_services::windows_files;

use super::{
    AppError, HookPoint, Scratch, TestResult, claim_published, test_hooks, windows_short_name,
};

#[test]
fn valid_claim_retries_when_locks_dir_removed_before_pin() -> TestResult {
    let scratch = Scratch::new("win-locks-removed")?;
    let parent = std::fs::canonicalize(scratch.path())?;
    let locks = parent.join(".ma2a-a2a-locks");
    windows_files::create_protected_dir(&locks)?;

    let hook_fired = Arc::new(AtomicBool::new(false));
    let hook_fired_cb = Arc::clone(&hook_fired);
    let remove_locks = locks.clone();
    let _hook = test_hooks::install(HookPoint::LocksCreated, &locks, move || {
        hook_fired_cb.store(true, Ordering::Release);
        let _removed = std::fs::remove_dir(&remove_locks);
    });

    let token = parent.join("valid-token");
    let held = claim_published(&token, "secret-token").map_err(|error| error.to_string())?;
    assert!(hook_fired.load(Ordering::Acquire), "hook must have fired");
    assert_eq!(std::fs::read_to_string(&token)?, "secret-token");
    assert!(locks.is_dir());
    drop(held);
    Ok(())
}

#[test]
fn setup_error_after_creating_locks_dir_cleans_up_locks_dir() -> TestResult {
    let scratch = Scratch::new("win-locks-setup-err")?;
    let parent = std::fs::canonicalize(scratch.path())?;
    let locks = parent.join(".ma2a-a2a-locks");

    let hook_fired = Arc::new(AtomicBool::new(false));
    let hook_fired_cb = Arc::clone(&hook_fired);
    let weaken_locks = scratch.path().join(".ma2a-a2a-locks");
    let _hook = test_hooks::install(HookPoint::LocksCreated, &locks, move || {
        hook_fired_cb.store(true, Ordering::Release);
        let status = std::process::Command::new("icacls")
            .arg(&weaken_locks)
            .args(["/grant", "*S-1-1-0:(OI)(CI)(R)"])
            .stdout(std::process::Stdio::null())
            .status();
        assert!(status.is_ok_and(|exit| exit.success()));
    });

    let result = claim_published(&parent.join("valid-token"), "secret-token");
    assert!(hook_fired.load(Ordering::Acquire), "hook must have fired");
    assert!(
        result.is_err(),
        "non-private lock directory must fail setup"
    );
    assert!(
        !locks.exists(),
        "a newly created .ma2a-a2a-locks must be removed when setup fails before taking a lease"
    );
    Ok(())
}

#[test]
fn refused_claim_cleans_up_locks_dir_after_concurrent_remove() -> TestResult {
    let scratch = Scratch::new("win-locks-recreate-clean")?;
    let parent = std::fs::canonicalize(scratch.path())?;
    let locks = parent.join(".ma2a-a2a-locks");
    windows_files::create_protected_dir(&locks)?;

    // Probe a second reserved name while `.ma2a-a2a-locks` occupies the first 8.3 slot so the
    // pre-check sees an unassigned alias and reaches `create_protected_dir`.
    let custom = parent.join(".ma2a-a2a-custom");
    std::fs::write(&custom, "probe")?;
    let short_custom = windows_short_name(&custom)?
        .ok_or("volume did not assign an 8.3 short name to .ma2a-a2a-custom")?;
    std::fs::remove_file(&custom)?;

    let hook_fired = Arc::new(AtomicBool::new(false));
    let hook_fired_cb = Arc::clone(&hook_fired);
    let remove_locks = locks.clone();
    let create_custom = custom.clone();
    let _hook = test_hooks::install(HookPoint::LocksCreated, &locks, move || {
        hook_fired_cb.store(true, Ordering::Release);
        let _removed = std::fs::remove_dir(&remove_locks);
        let _written = std::fs::write(&create_custom, "protected-reserved");
    });

    let refused = claim_published(&parent.join(&short_custom), "attacker-token");
    assert!(hook_fired.load(Ordering::Acquire), "hook must have fired");
    assert!(
        matches!(refused, Err(AppError::Usage(_))),
        "refused reserved alias must return Usage, got {refused:?}"
    );
    assert!(
        !locks.exists(),
        "refused claim that recreated .ma2a-a2a-locks after concurrent remove must clean it up"
    );
    assert_eq!(std::fs::read_to_string(&custom)?, "protected-reserved");
    Ok(())
}

#[test]
fn refused_claim_cleans_up_init_lock_after_concurrent_remove() -> TestResult {
    let scratch = Scratch::new("win-init-recreate-clean")?;
    let parent = std::fs::canonicalize(scratch.path())?;
    let locks = parent.join(".ma2a-a2a-locks");
    let init = locks.join(".ma2a-a2a-init");
    windows_files::create_protected_dir(&locks)?;
    std::fs::write(&init, b"")?;

    let custom = parent.join(".ma2a-a2a-custom");
    std::fs::write(&custom, "probe")?;
    let short_custom = windows_short_name(&custom)?
        .ok_or("volume did not assign an 8.3 short name to .ma2a-a2a-custom")?;
    std::fs::remove_file(&custom)?;

    let hook_fired = Arc::new(AtomicBool::new(false));
    let hook_fired_cb = Arc::clone(&hook_fired);
    let remove_init = init.clone();
    let create_custom = custom.clone();
    let _hook = test_hooks::install(HookPoint::InitLockExists, &locks, move || {
        hook_fired_cb.store(true, Ordering::Release);
        let _removed = std::fs::remove_file(&remove_init);
        let _written = std::fs::write(&create_custom, "protected-reserved");
    });

    let refused = claim_published(&parent.join(&short_custom), "attacker-token");
    assert!(hook_fired.load(Ordering::Acquire), "hook must have fired");
    assert!(
        matches!(refused, Err(AppError::Usage(_))),
        "refused reserved alias must return Usage, got {refused:?}"
    );
    assert!(
        !init.exists(),
        "refused claim that recreated .ma2a-a2a-init after concurrent remove must clean it up"
    );
    assert_eq!(std::fs::read_to_string(&custom)?, "protected-reserved");
    Ok(())
}
