//! Tests for the Windows file-handle helpers.

use std::os::windows::fs::OpenOptionsExt as _;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, READ_CONTROL,
};

use super::{create_protected_dir, file_id, final_path, pin_directory, pin_private_directory};
use crate::windows_acl::{current_user_matcher, owner_and_dacl};

fn open_directory(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

#[test]
fn a_protected_directory_is_private_from_the_moment_it_exists()
-> Result<(), Box<dyn std::error::Error>> {
    let user = current_user_matcher()?;
    let base = std::env::temp_dir().join(format!("ma2a-acl-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    let path = base.join("private");
    create_protected_dir(&path)?;
    assert!(
        create_protected_dir(&path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists)
    );
    let (private, inherited) = (open_directory(&path)?, open_directory(&base)?);
    let sddl = owner_and_dacl(&private)?;
    assert!(crate::sddl::is_private(&sddl, &user), "{sddl}");
    // The user's own SID text and its system alias, where it has one, both resolve to it.
    let full = crate::windows_security::current_process_user_sid()?.to_sddl()?;
    assert!(user(&full));
    assert!(!user("SY") || full == "S-1-5-18");
    assert!(!user("S-1-5-21-1-2-3-500"));
    // A directory made the ordinary way inherits from the temporary directory.
    let sddl = owner_and_dacl(&inherited)?;
    assert!(!crate::sddl::is_private(&sddl, &user), "{sddl}");
    // Identity and location come from the handle.
    assert_eq!(file_id(&private)?, file_id(&open_directory(&path)?)?);
    assert_ne!(file_id(&private)?, file_id(&inherited)?);
    assert_eq!(final_path(&private)?, std::fs::canonicalize(&path)?);
    drop((private, inherited));
    std::fs::remove_dir_all(&base)?;
    Ok(())
}

#[test]
fn only_a_private_directory_itself_is_pinned() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-pin-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    let (private, junction) = (base.join("private"), base.join("junction"));
    create_protected_dir(&private)?;
    let linked = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([&junction, &private])
        .stdout(std::process::Stdio::null())
        .status()?;

    let pinned = pin_private_directory(&private);
    let moved = std::fs::rename(&private, base.join("moved"));
    let (through_link, shared) = (
        pin_private_directory(&junction),
        pin_private_directory(&base),
    );

    let was_pinned = pinned.map(drop);
    std::fs::remove_dir(&junction)?;
    std::fs::remove_dir_all(&base)?;
    assert!(linked.success());
    assert!(was_pinned.is_ok(), "{was_pinned:?}");
    assert!(moved.is_err(), "{moved:?}");
    assert!(through_link.is_err() && shared.is_err());
    Ok(())
}

#[test]
fn a_pinned_directory_and_its_parent_cannot_be_renamed() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-pin-rename-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    let parent = base.join("parent");
    let pinned = parent.join("pinned");
    std::fs::create_dir_all(&pinned)?;

    let pin = pin_directory(&pinned);
    let moved = std::fs::rename(&pinned, parent.join("moved"));
    let parent_moved = std::fs::rename(&parent, base.join("moved"));

    let was_pinned = pin.map(drop);
    std::fs::remove_dir_all(&base)?;
    assert!(was_pinned.is_ok(), "{was_pinned:?}");
    assert!(moved.is_err(), "{moved:?}");
    assert!(parent_moved.is_err(), "{parent_moved:?}");
    Ok(())
}

#[test]
fn create_protected_dir_and_file_accept_paths_crossing_legacy_limit()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::windows::ffi::OsStrExt as _;

    let user = current_user_matcher()?;
    let base = std::env::temp_dir().join(format!("ma2a-long-obj-{}", std::process::id()));
    if let Ok(canon) = std::fs::canonicalize(&base) {
        let _stale = std::fs::remove_dir_all(&canon);
    }
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    let canon_base = std::fs::canonicalize(&base)?;
    let base_len = base.as_os_str().encode_wide().count();
    let pad_len = 230_usize.saturating_sub(base_len).max(32);
    let parent = base.join("p".repeat(pad_len));
    std::fs::create_dir(&parent)?;

    let long_dir = parent.join("d".repeat(30));
    assert!(long_dir.as_os_str().encode_wide().count() > 260);
    create_protected_dir(&long_dir)?;
    let dir_handle = open_directory(&long_dir)?;
    let dir_sddl = owner_and_dacl(&dir_handle)?;
    assert!(crate::sddl::is_private(&dir_sddl, &user), "{dir_sddl}");

    let long_file = long_dir.join("secret-file.bin");
    let file_handle = super::create_protected_file(&long_file)?;
    drop(file_handle);
    let reopened = std::fs::OpenOptions::new().read(true).open(
        canon_base
            .join("p".repeat(pad_len))
            .join("d".repeat(30))
            .join("secret-file.bin"),
    )?;
    let file_sddl = owner_and_dacl(&reopened)?;
    assert!(crate::sddl::is_private(&file_sddl, &user), "{file_sddl}");

    let verbatim_dir = canon_base.join("verbatim-dir");
    create_protected_dir(&verbatim_dir)?;
    let verbatim_file = verbatim_dir.join("verbatim-file");
    drop(super::create_protected_file(&verbatim_file)?);

    drop((dir_handle, reopened));
    std::fs::remove_dir_all(&canon_base)?;
    Ok(())
}

#[test]
fn actual_entry_name_rejects_dos_wildcards_and_enforces_literal_match()
-> Result<(), Box<dyn std::error::Error>> {
    use std::ffi::OsStr;

    let base = std::env::temp_dir().join(format!("ma2a-actual-name-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    std::fs::write(base.join("important.txt"), b"keep")?;

    for wildcard in [
        "<",
        ">",
        "\"",
        "important\"",
        "important<",
        "important>",
        "important*",
        "important?",
        "important.txt.",
        "important.txt ",
        "bad\x01",
        ".",
        "..",
    ] {
        assert_eq!(
            super::actual_entry_name(&base, OsStr::new(wildcard))?,
            None,
            "{wildcard}: actual_entry_name must not match via wildcard or normalization"
        );
    }
    assert_eq!(
        super::actual_entry_name(&base, OsStr::new("IMPORTANT.TXT"))?,
        Some(std::ffi::OsString::from("important.txt"))
    );

    std::fs::remove_dir_all(&base)?;
    Ok(())
}

#[test]
fn eq_ignore_case_matches_unicode_case_variants() {
    use std::ffi::OsStr;

    assert!(super::eq_ignore_case(
        OsStr::new("caf\u{00e9}.txt"),
        OsStr::new("CAF\u{00c9}.TXT")
    ));
    assert!(super::eq_ignore_case(
        OsStr::new("report.txt"),
        OsStr::new("REPORT.TXT")
    ));
    assert!(!super::eq_ignore_case(
        OsStr::new("REPORT~1.TXT"),
        OsStr::new("report-long-name.txt")
    ));
}
