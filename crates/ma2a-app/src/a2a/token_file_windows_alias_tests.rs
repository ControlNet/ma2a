//! Native Windows regression tests for nested reserved ancestors, clean refusal of reserved
//! 8.3 aliases, and late alias collisions during publication.

use super::{Scratch, TestResult, claim, windows_short_name};
use crate::{AppError, a2a::token_file::claim_published};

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
