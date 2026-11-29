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
