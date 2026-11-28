use std::path::Path;

use windows_sys::Win32::{
    Security::{ACE_FLAGS, CONTAINER_INHERIT_ACE, INHERIT_ONLY_ACE, OBJECT_INHERIT_ACE},
    Storage::FileSystem::{FILE_ALL_ACCESS, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ},
};

use super::{
    PathKind, apply_windows_acl, ensure_private_dir, validate_local_absolute,
    validate_private_file, validate_private_path, windows_acl, windows_ops, windows_sid,
};
use crate::StoreError;

fn set_owner_and_dacl(
    path: &Path,
    owner: &windows_sid::Sid,
    rules: &[(u32, ACE_FLAGS, &windows_sid::Sid)],
) -> std::io::Result<()> {
    let mut storage = windows_acl::build_acl(rules)?;
    windows_acl::apply_owner_and_dacl(
        &windows_ops::open(path, true)?,
        owner,
        storage
            .as_mut_ptr()
            .cast::<windows_sys::Win32::Security::ACL>(),
    )
}

/// Replaces the file's DACL with protected rules: the current user with `rights`, and
/// SYSTEM with full control when `system`.
fn set_rules(path: &Path, rights: u32, system: bool) -> std::io::Result<()> {
    let (user, local_system) = (windows_sid::current_user()?, windows_sid::local_system()?);
    let mut rules = vec![(rights, 0, &user)];
    if system {
        rules.push((FILE_ALL_ACCESS, 0, &local_system));
    }
    set_owner_and_dacl(path, &user, &rules)
}

#[test]
fn only_full_control_for_the_user_and_system_counts_as_private()
-> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("ma2a-acl-{}", std::process::id()));
    std::fs::write(&path, b"")?;
    // A file made the ordinary way inherits from the temporary directory.
    assert!(validate_private_file(&path, "test").is_err());
    apply_windows_acl(&path, "test", PathKind::File)?;
    assert!(validate_private_file(&path, "test").is_ok());
    // A missing SYSTEM rule, and partial rights for the user, are refused. Partial rights come
    // last: they take away the right to change the owner again, and without the backup and
    // restore privileges nothing can rewrite the rules after them. The temporary directory
    // still lets the user delete the file.
    set_rules(&path, FILE_ALL_ACCESS, false)?;
    assert!(validate_private_file(&path, "test").is_err());
    set_rules(&path, FILE_ALL_ACCESS, true)?;
    assert!(validate_private_file(&path, "test").is_ok());
    set_rules(&path, FILE_GENERIC_READ | FILE_GENERIC_EXECUTE, true)?;
    assert!(validate_private_file(&path, "test").is_err());
    std::fs::remove_file(&path)?;
    Ok(())
}

#[test]
fn only_a_path_on_a_drive_letter_counts_as_local() {
    assert!(validate_local_absolute(Path::new(r"C:\state")).is_ok());
    assert!(validate_local_absolute(Path::new(r"\\?\C:\state")).is_ok());
    for remote in [
        r"\\server\share\state",
        r"\\?\UNC\server\share\state",
        r"\\?\GLOBALROOT\Device\Mup\server\share\state",
        r"\\.\pipe\state",
    ] {
        assert!(
            matches!(
                validate_local_absolute(Path::new(remote)),
                Err(StoreError::InvalidStateDirectory)
            ),
            "{remote}"
        );
    }
}

#[test]
fn a_drive_letter_mapped_to_a_network_share_is_refused_before_anything_is_created()
-> Result<(), Box<dyn std::error::Error>> {
    let subst = |args: &[&str]| std::process::Command::new("subst").args(args).status();
    // A free drive letter, mapped to the administrative share of this machine's C: drive.
    let drive = (b'G'..=b'Y')
        .rev()
        .map(|letter| format!("{}:", char::from(letter)))
        .find(|drive| !Path::new(&format!(r"{drive}\")).exists())
        .ok_or("no free drive letter")?;
    assert!(subst(&[&drive, r"\\localhost\C$"])?.success());
    let name = format!("ma2a-acl-mapped-{}", std::process::id());
    let result = ensure_private_dir(Path::new(&format!(r"{drive}\{name}\state")), "test");
    let unmapped = subst(&[&drive, "/D"])?;
    let created = Path::new(r"C:\").join(&name);
    let was_created = created.exists();
    let _cleanup = std::fs::remove_dir_all(&created);
    assert!(unmapped.success());
    assert!(
        matches!(result, Err(StoreError::InvalidStateDirectory)),
        "{result:?}"
    );
    assert!(!was_created);
    Ok(())
}

#[test]
fn a_state_path_below_a_link_to_a_network_share_is_refused_before_anything_is_created()
-> Result<(), Box<dyn std::error::Error>> {
    // Given: a directory on C:, and two local links to it, one through this machine's C$ share.
    let name = format!("ma2a-acl-linked-{}", std::process::id());
    let target = Path::new(r"C:\").join(&name);
    let (remote, local) = (
        std::env::temp_dir().join(format!("{name}-remote")),
        std::env::temp_dir().join(format!("{name}-local")),
    );
    std::fs::create_dir(&target)?;
    std::os::windows::fs::symlink_dir(format!(r"\\localhost\C$\{name}"), &remote)?;
    std::os::windows::fs::symlink_dir(&target, &local)?;

    // When: state is asked for below each link.
    let refused = ensure_private_dir(&remote.join("state"), "test");
    let was_created = target.join("state").exists();
    let accepted = validate_local_absolute(&local.join("state"));

    // Then: only the link to a local directory is accepted, and nothing is created on the share.
    std::fs::remove_dir(&remote)?;
    std::fs::remove_dir(&local)?;
    let _cleanup = std::fs::remove_dir_all(&target);
    assert!(
        matches!(refused, Err(StoreError::InvalidStateDirectory)),
        "{refused:?}"
    );
    assert!(!was_created);
    assert!(accepted.is_ok(), "{accepted:?}");
    Ok(())
}

/// A link whose target cannot be reached cannot be shown to be local.
#[test]
fn a_state_path_below_a_dangling_link_to_a_network_share_is_refused()
-> Result<(), Box<dyn std::error::Error>> {
    // Given: a local link to a directory on this machine's C$ share that does not exist.
    let name = format!("ma2a-acl-dangling-{}", std::process::id());
    let link = std::env::temp_dir().join(&name);
    std::os::windows::fs::symlink_dir(format!(r"\\localhost\C$\{name}"), &link)?;

    // When
    let refused = ensure_private_dir(&link.join("state"), "test");

    // Then
    std::fs::remove_dir(&link)?;
    assert!(
        matches!(refused, Err(StoreError::InvalidStateDirectory)),
        "{refused:?}"
    );
    Ok(())
}

#[test]
fn a_rule_for_children_alone_is_not_full_control_over_the_directory()
-> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("ma2a-acl-children-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&path);
    std::fs::create_dir(&path)?;
    let (user, system) = (windows_sid::current_user()?, windows_sid::local_system()?);
    let inherit = CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE;
    let set_system_flags = |flags| {
        let rules = [
            (FILE_ALL_ACCESS, inherit, &user),
            (FILE_ALL_ACCESS, flags, &system),
        ];
        set_owner_and_dacl(&path, &user, &rules)
    };
    // SYSTEM's full control applies to the directory's children only.
    set_system_flags(inherit | INHERIT_ONLY_ACE)?;
    assert!(validate_private_path(&path, "test", PathKind::Directory).is_err());
    // The same rule, applying to the directory too, is the private ACL the Store sets.
    set_system_flags(inherit)?;
    validate_private_path(&path, "test", PathKind::Directory)?;
    std::fs::remove_dir(&path)?;
    Ok(())
}

#[test]
fn a_junction_is_refused_as_a_link_and_never_protected() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-acl-junction-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    let (target, link) = (base.join("target"), base.join("link"));
    std::fs::create_dir_all(&target)?;
    apply_windows_acl(&target, "test", PathKind::Directory)?;
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([&link, &target])
        .stdout(std::process::Stdio::null())
        .status()?;
    assert!(status.success(), "mklink /J failed: {status}");

    let validated = ensure_private_dir(&link, "test");
    assert!(
        matches!(validated, Err(StoreError::InsecurePermissions { .. })),
        "{validated:?}"
    );
    let applied = apply_windows_acl(&link, "test", PathKind::Directory);
    assert!(
        matches!(applied, Err(StoreError::InsecurePermissions { .. })),
        "{applied:?}"
    );
    std::fs::remove_dir(&link)?;
    std::fs::remove_dir_all(&base)?;
    Ok(())
}

#[test]
fn create_private_file_passes_validation_immediately_without_post_hoc_protect()
-> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-acl-create-file-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    apply_windows_acl(&base, "test", PathKind::Directory)?;
    let path = base.join("atomic.tmp");

    let file = windows_acl::create_private_file(&path)?;
    drop(file);

    // No post-hoc protect step ran; the created file must already pass validation.
    validate_private_file(&path, "test")?;
    let duplicate = windows_acl::create_private_file(&path);
    assert!(
        matches!(duplicate, Err(ref error) if error.kind() == std::io::ErrorKind::AlreadyExists),
        "{duplicate:?}"
    );
    std::fs::remove_dir_all(&base)?;
    Ok(())
}

#[test]
fn ensure_private_dir_creates_intermediate_directories_with_protected_dacl()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::windows::ffi::OsStrExt as _;

    let base = std::env::temp_dir().join(format!("ma2a-acl-mkdirs-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    let (user, system, admins) = (
        windows_sid::current_user()?,
        windows_sid::local_system()?,
        windows_sid::administrators()?,
    );
    let inherit = CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE;
    set_owner_and_dacl(
        &base,
        &user,
        &[
            (FILE_ALL_ACCESS, inherit, &user),
            (FILE_ALL_ACCESS, inherit, &system),
            (FILE_ALL_ACCESS, inherit, &admins),
        ],
    )?;
    assert!(validate_private_path(&base, "test", PathKind::Directory).is_err());

    let atomic = base.join("atomic");
    windows_acl::create_private_dir(&atomic)?;
    validate_private_path(&atomic, "test", PathKind::Directory)?;
    let duplicate = windows_acl::create_private_dir(&atomic);
    assert!(
        matches!(duplicate, Err(ref error) if error.kind() == std::io::ErrorKind::AlreadyExists),
        "{duplicate:?}"
    );

    let mid = base.join("mid");
    let leaf = mid.join("leaf");
    ensure_private_dir(&leaf, "test")?;
    validate_private_path(&mid, "test", PathKind::Directory)?;
    validate_private_path(&leaf, "test", PathKind::Directory)?;

    let pad = 250_usize.saturating_sub(base.as_os_str().encode_wide().count());
    let long_dir = base.join("d".repeat(pad.max(32))).join("nested");
    ensure_private_dir(&long_dir, "test")?;
    validate_private_path(&long_dir, "test", PathKind::Directory)?;

    std::fs::remove_dir_all(&base)?;
    Ok(())
}
