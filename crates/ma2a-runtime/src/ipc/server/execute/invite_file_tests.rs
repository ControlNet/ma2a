//! Tests for writing invitation ticket files.

use super::Destination;

#[test]
fn only_a_new_file_in_an_existing_directory_is_accepted() -> Result<(), std::io::Error> {
    let directory = std::env::temp_dir().join(format!("ma2a-invite-check-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory)?;
    std::fs::write(directory.join("taken"), b"")?;
    let path = |name: &str| directory.join(name).to_string_lossy().into_owned();

    assert!(Destination::open(&path("ticket")).is_ok());
    assert!(Destination::open(&path("taken")).is_err());
    assert!(Destination::open(&path("missing/ticket")).is_err());
    assert!(Destination::open(&path("taken/ticket")).is_err());
    assert!(Destination::open("").is_err());
    assert!(Destination::open(&path("..")).is_err());
    assert!(Destination::open(&path("ti\0cket")).is_err());
    assert!(Destination::open(&format!("{}/", path("ticket"))).is_err());
    assert!(Destination::open(&format!("{}/.", path("ticket"))).is_err());
    assert!(Destination::open(&path(&"t".repeat(300))).is_err());
    std::fs::remove_dir_all(&directory)
}

#[test]
fn a_ticket_is_written_once_and_never_replaces_an_existing_file()
-> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-invite-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    let output = base.join("ticket");
    let path = output.to_str().ok_or("path")?;
    Destination::open(path)?.write(b"secret")?;
    assert_eq!(std::fs::read(&output)?, b"secret\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&output)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // An existing file is never replaced, and no extra file is left either way.
    assert!(Destination::open(path).is_err());
    assert_eq!(std::fs::read(&output)?, b"secret\n");
    let names = std::fs::read_dir(&base)?
        .map(|entry| Ok(entry?.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(names, ["ticket"]);
    std::fs::remove_dir_all(&base)?;
    Ok(())
}

/// An owner may create a named file in a directory it can write and search but not list.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn a_ticket_is_written_into_a_write_and_search_only_directory()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;
    let base = std::env::temp_dir().join(format!("ma2a-invite-wx-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o300))?;
    let output = base.join("ticket");
    let path = output.to_str().ok_or("path")?;

    let written = Destination::open(path).and_then(|ticket| ticket.write(b"secret"));

    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))?;
    let ticket = std::fs::read(&output);
    std::fs::remove_dir_all(&base)?;
    assert!(written.is_ok(), "{written:?}");
    assert_eq!(ticket?, b"secret\n");
    Ok(())
}

/// The output file is created when the destination is opened, before the invitation is
/// committed, so a directory no file can be created in is refused then; one never written is
/// removed when the destination is dropped.
#[test]
fn a_destination_creates_its_file_when_opened_and_removes_it_unless_written()
-> Result<(), Box<dyn std::error::Error>> {
    let base = std::env::temp_dir().join(format!("ma2a-invite-open-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&base);
    std::fs::create_dir(&base)?;
    let output = base.join("ticket");
    let path = output.to_str().ok_or("path")?;
    let opened = Destination::open(path)?;
    let created = std::fs::read_dir(&base)?.count();
    drop(opened);
    let left = std::fs::read_dir(&base)?.count();
    set_writable(&base, false)?;
    let unwritable = Destination::open(path).map(drop);
    set_writable(&base, true)?;
    let left_unwritable = std::fs::read_dir(&base)?.count();
    std::fs::remove_dir_all(&base)?;
    assert_eq!((created, left, left_unwritable), (1, 0, 0));
    assert!(unwritable.is_err());
    Ok(())
}

/// Lets, or stops, the current account adding entries to `directory`.
fn set_writable(directory: &std::path::Path, writable: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = if writable { 0o700 } else { 0o500 };
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        // A rule that denies everyone adding a file (WD) or a subdirectory (AD).
        let mut icacls = std::process::Command::new("icacls");
        icacls.arg(directory).stdout(std::process::Stdio::null());
        if writable {
            icacls.args(["/remove:d", "*S-1-1-0"]);
        } else {
            icacls.args(["/deny", "*S-1-1-0:(WD,AD)"]);
        }
        let status = icacls.status()?;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("icacls: {status}")))
        }
    }
}
