//! Tests for the Files service's directory handles on Unix.

use std::{fs, path::PathBuf};

use ma2a_core::service::ServiceError;

use super::Directory;

fn temp_root(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-files-{label}-{}", std::process::id()));
    let _stale = fs::remove_dir_all(&base);
    fs::create_dir_all(&base)?;
    Ok(base.canonicalize()?)
}

#[cfg(target_os = "linux")]
#[test]
fn open_root_traverses_execute_only_ancestor() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;

    let base = temp_root("unix-exec-only")?;
    let ancestor = base.join("traverse-only");
    let root = ancestor.join("export");
    fs::create_dir_all(&root)?;
    fs::write(root.join("ok"), b"hi")?;
    fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o111))?;

    let opened = Directory::open_root(&root);

    fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o755))?;
    fs::remove_dir_all(&base)?;
    assert!(opened.is_ok(), "{opened:?}");
    Ok(())
}

#[test]
fn is_noreplace_unsupported_classifies_fallback_errnos() {
    use rustix::io::Errno;

    for errno in [Errno::INVAL, Errno::NOSYS, Errno::OPNOTSUPP, Errno::NOTSUP] {
        assert!(super::is_noreplace_unsupported(errno), "{errno:?}");
    }
    for errno in [Errno::EXIST, Errno::ACCESS, Errno::NOENT] {
        assert!(!super::is_noreplace_unsupported(errno), "{errno:?}");
    }
}

#[test]
fn rename_no_clobber_falls_back_to_hard_link_on_notsup_and_refuses_directories()
-> Result<(), Box<dyn std::error::Error>> {
    use rustix::io::Errno;

    let base = temp_root("unix-noreplace-fallback")?;
    fs::write(base.join("src.txt"), b"hello")?;
    fs::write(base.join("existing.txt"), b"keep")?;
    std::os::unix::fs::symlink("src.txt", base.join("link"))?;
    fs::create_dir(base.join("subdir"))?;
    let dir = Directory::open_root(&base)?;

    assert_eq!(
        dir.rename_no_clobber_with(("src.txt", &dir, "dst.txt"), |_, _, _, _| Err(
            Errno::NOTSUP
        )),
        Ok(())
    );
    assert!(!base.join("src.txt").exists());
    assert_eq!(fs::read(base.join("dst.txt"))?, b"hello");

    assert_eq!(
        dir.rename_no_clobber_with(("dst.txt", &dir, "existing.txt"), |_, _, _, _| Err(
            Errno::OPNOTSUPP
        )),
        Err(ServiceError::AlreadyExists)
    );
    assert_eq!(fs::read(base.join("dst.txt"))?, b"hello");
    assert_eq!(fs::read(base.join("existing.txt"))?, b"keep");

    assert_eq!(
        dir.rename_no_clobber_with(("link", &dir, "moved-link"), |_, _, _, _| Err(Errno::INVAL)),
        Ok(())
    );
    assert!(
        fs::symlink_metadata(base.join("moved-link"))?
            .file_type()
            .is_symlink()
    );
    assert!(!base.join("link").exists());

    assert_eq!(
        dir.rename_no_clobber_with(("subdir", &dir, "moved-dir"), |_, _, _, _| Err(
            Errno::NOSYS
        )),
        Err(ServiceError::Io)
    );
    assert!(base.join("subdir").is_dir());

    assert_eq!(
        dir.rename_no_clobber_with(("dst.txt", &dir, "never.txt"), |_, _, _, _| Err(
            Errno::ACCESS
        )),
        Err(ServiceError::PermissionDenied)
    );
    fs::remove_dir_all(&base)?;
    Ok(())
}
